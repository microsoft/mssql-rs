// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(test)]
mod common;

mod client_based_iterators {
    use crate::common::{build_tcp_datasource, create_context, init_tracing};
    use futures::lock::Mutex;
    use mssql_tds::connection::tds_client::{CursorColumn, ResultSet};
    use mssql_tds::connection_provider::tds_connection_provider::TdsConnectionProvider;
    use mssql_tds::datatypes::column_values::ColumnValues;
    use mssql_tds::datatypes::sqldatatypes::TdsDataType;
    use mssql_tds::datatypes::sqltypes::SqlType;
    use mssql_tds::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};
    use std::sync::Arc;

    #[ctor::ctor]
    fn init() {
        init_tracing();
    }

    #[tokio::test]
    async fn test_multiquery_iteration() -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;
        let query = "SELECT TOP(2) * FROM sys.all_objects; SELECT 1";

        client.execute(query.to_string(), ()).await?;
        let mut row_count = 0;
        loop {
            while client.next_row().await?.is_some() {
                row_count += 1;
            }

            if !client.advance_to_rows().await? {
                break;
            }
        }
        assert_eq!(
            row_count, 3,
            "Expected 3 rows from the multi-query execution"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_orderby_token_in_query() -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;
        let query = "SELECT TOP 1 
            name, 
            database_id, 
            create_date 
            FROM sys.databases 
            ORDER BY name;";

        client.execute(query.to_string(), ()).await?;
        let mut row_count = 0;
        loop {
            while client.next_row().await?.is_some() {
                row_count += 1;
            }

            if !client.advance_to_rows().await? {
                break;
            }
        }
        assert_eq!(
            row_count, 1,
            "Expected 3 rows from the multi-query execution"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_incomplete_resultset_iteration() -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;
        let query = "SELECT TOP(2) * FROM sys.all_objects; SELECT 1";

        client.execute(query.to_string(), ()).await?;
        let mut row_count = 0;

        if client.next_row().await?.is_some() {
            row_count += 1;
        }
        client.close_query().await?;

        assert_eq!(
            row_count, 1,
            "Expected 1 row from the incomplete result set execution"
        );
        let mut row_count = 0;
        client.execute(query.to_string(), ()).await?;
        loop {
            while client.next_row().await?.is_some() {
                row_count += 1;
            }
            if !client.advance_to_rows().await? {
                break;
            }
        }

        client.close_query().await?;
        assert_eq!(
            row_count, 3,
            "Expected 3 rows from the multi-query execution on connection reuse."
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_bad_query_error_followed_by_valid_query() -> Result<(), Box<dyn std::error::Error>>
    {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;
        let query = "bad bad query";

        let err = client.execute(query.to_string(), ()).await;
        assert!(err.is_err(), "Expected error for bad query");

        let query = "SELECT TOP(2) * FROM sys.all_objects; SELECT 1";
        client.execute(query.to_string(), ()).await?;
        let mut row_count = 0;
        loop {
            while client.next_row().await?.is_some() {
                row_count += 1;
            }
            if !client.advance_to_rows().await? {
                break;
            }
        }
        assert_eq!(
            row_count, 3,
            "Expected 3 rows from the valid query execution after bad query"
        );
        Ok(())
    }

    // This test will fail in Azure since DB creation from TSQL as well as USE statements are not allowed.
    #[tokio::test]
    async fn test_use_database_statement() -> Result<(), Box<dyn std::error::Error>> {
        if crate::common::capability_missing("use_database") {
            return Ok(());
        }
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;
        let create_database_query = "IF DB_ID('TestDB') IS NULL CREATE DATABASE TestDB";

        client
            .execute(create_database_query.to_string(), ())
            .await?;
        let use_database_query = "USE TestDB";
        client.execute(use_database_query.to_string(), ()).await?;

        Ok(())
    }

    #[tokio::test]
    async fn test_stored_proc_with_query_and_output() -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;
        let client = Arc::new(Mutex::new(client));

        // Create a stored procedure with an output parameter
        let create_proc = "CREATE PROCEDURE #test_proc        
             @paramIn int,
            @paramOut int output
         AS
         BEGIN
            select 1
           set @paramOut = @paramIn
         END";
        client
            .lock()
            .await
            .execute(create_proc.to_string(), ())
            .await?;
        client.lock().await.close_query().await?;

        let proc_name = "#test_proc".to_string();
        let named_parameters = vec![
            RpcParameter::new(
                Some("@paramIn".into()),
                StatusFlags::NONE,
                SqlType::Int(Some(42)),
            ),
            RpcParameter::new(
                Some("@paramOut".into()),
                StatusFlags::BY_REF_VALUE,
                SqlType::Int(None),
            ),
        ];
        client
            .lock()
            .await
            .execute_stored_procedure(proc_name, None, Some(named_parameters), ())
            .await?;
        let mut binding = client.lock().await;
        assert!(
            binding.on_rows(),
            "expected the result set to be positioned on rows"
        );
        {
            let _ = binding.get_metadata();
            let mut row_count = 0;

            while (binding.next_row().await?).is_some() {
                row_count += 1;
            }
            assert_eq!(
                row_count, 1,
                "Expected 1 row from the stored procedure execution with output parameter"
            );
        }

        // Move once more till we read the return values.
        while binding.advance_to_rows().await? {
            // Continue to next result set if available
        }

        let output_param = binding.get_return_values();

        assert!(output_param.len() == 1);

        Ok(())
    }

    #[tokio::test]
    async fn test_query_date_time_types_metadata() -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        // Query that returns various date/time types with explicit scales
        let query = r#"
            SELECT 
                CAST('14:30:45.1234567' AS TIME(7)) AS time_col,
                CAST('2024-03-15' AS DATE) AS date_col,
                CAST('2024-03-15 14:30:45.123' AS DATETIME) AS datetime_col,
                CAST('2024-03-15 14:30:45.1234567' AS DATETIME2(7)) AS datetime2_col,
                CAST('2024-03-15 14:30:00' AS SMALLDATETIME) AS smalldatetime_col,
                CAST('2024-03-15 14:30:45.1234567 +05:30' AS DATETIMEOFFSET(7)) AS datetimeoffset_col
        "#;

        client.execute(query.to_string(), ()).await?;

        // Get metadata and verify it was parsed correctly
        assert!(client.on_rows(), "Expected a resultset");
        let metadata = client.get_metadata();

        // Verify we have 6 columns
        assert_eq!(metadata.len(), 6, "Expected 6 date/time columns");

        // Verify TIME(7) metadata - should have length 5 and scale 7
        let time_col = &metadata[0];
        assert_eq!(time_col.column_name, "time_col");
        assert_eq!(time_col.type_info.length, 5, "TIME(7) should have length 5");
        let time_scale = time_col.get_scale();
        assert_eq!(time_scale, Some(7), "TIME(7) should have scale 7");

        // Verify DATE metadata - should have length 3
        let date_col = &metadata[1];
        assert_eq!(date_col.column_name, "date_col");
        assert_eq!(date_col.type_info.length, 3, "DATE should have length 3");

        // Verify DATETIME metadata - should have length 8
        let datetime_col = &metadata[2];
        assert_eq!(datetime_col.column_name, "datetime_col");
        assert_eq!(
            datetime_col.type_info.length, 8,
            "DATETIME should have length 8"
        );

        // Verify DATETIME2(7) metadata - should have length 8 (5 for time + 3 for date) and scale 7
        let datetime2_col = &metadata[3];
        assert_eq!(datetime2_col.column_name, "datetime2_col");
        assert_eq!(
            datetime2_col.type_info.length, 8,
            "DATETIME2(7) should have length 8"
        );
        let datetime2_scale = datetime2_col.get_scale();
        assert_eq!(datetime2_scale, Some(7), "DATETIME2(7) should have scale 7");

        // Verify SMALLDATETIME metadata - should have length 4
        let smalldatetime_col = &metadata[4];
        assert_eq!(smalldatetime_col.column_name, "smalldatetime_col");
        assert_eq!(
            smalldatetime_col.type_info.length, 4,
            "SMALLDATETIME should have length 4"
        );

        // Verify DATETIMEOFFSET(7) metadata - should have length 10 (5 for time + 3 for date + 2 for offset) and scale 7
        let datetimeoffset_col = &metadata[5];
        assert_eq!(datetimeoffset_col.column_name, "datetimeoffset_col");
        assert_eq!(
            datetimeoffset_col.type_info.length, 10,
            "DATETIMEOFFSET(7) should have length 10"
        );
        let datetimeoffset_scale = datetimeoffset_col.get_scale();
        assert_eq!(
            datetimeoffset_scale,
            Some(7),
            "DATETIMEOFFSET(7) should have scale 7"
        );

        // Also verify we can read the actual values
        let row = client.next_row().await?.expect("Expected a row");

        // Just verify we got values of the right types
        match &row[0] {
            mssql_tds::datatypes::column_values::ColumnValues::Time(_) => {}
            _ => panic!("Expected Time value"),
        }

        match &row[1] {
            mssql_tds::datatypes::column_values::ColumnValues::Date(_) => {}
            _ => panic!("Expected Date value"),
        }

        match &row[2] {
            mssql_tds::datatypes::column_values::ColumnValues::DateTime(_) => {}
            _ => panic!("Expected DateTime value"),
        }

        match &row[3] {
            mssql_tds::datatypes::column_values::ColumnValues::DateTime2(_) => {}
            _ => panic!("Expected DateTime2 value"),
        }

        match &row[4] {
            mssql_tds::datatypes::column_values::ColumnValues::SmallDateTime(_) => {}
            _ => panic!("Expected SmallDateTime value"),
        }

        match &row[5] {
            mssql_tds::datatypes::column_values::ColumnValues::DateTimeOffset(_) => {}
            _ => panic!("Expected DateTimeOffset value"),
        }

        Ok(())
    }

    /// Test that verifies packet size negotiation works correctly.
    ///
    /// This test reproduces the bug where `notify_session_setting_change` only updated
    /// `self.packet_size` but NOT `self.tds_read_buffer.max_packet_size`. This caused
    /// the validation check to reject valid packets that exceeded the initial 4096-byte
    /// limit but were within the negotiated size (e.g., 8000 bytes).
    ///
    /// The test executes a query that returns enough data to require the negotiated
    /// packet size, which would fail with "TDS packet length 8000 exceeds negotiated
    /// max packet size 4096" if the buffer's max_packet_size wasn't properly updated.
    #[tokio::test]
    async fn test_query_with_negotiated_packet_size() -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        // Query that returns a large result set to trigger the negotiated packet size.
        // The REPLICATE function creates a string large enough to potentially span
        // multiple TDS packets at the negotiated size (typically 8000 bytes).
        // This would fail with "TDS packet length 8000 exceeds negotiated max packet size 4096"
        // if the read buffer's max_packet_size wasn't updated after login negotiation.
        let query = "SELECT REPLICATE('X', 5000) AS LargeColumn, 
                            REPLICATE('Y', 5000) AS AnotherLargeColumn,
                            1 AS SmallColumn";

        client.execute(query.to_string(), ()).await?;

        let mut row_count = 0;
        while let Some(row) = client.next_row().await? {
            row_count += 1;

            // Verify we got the expected data
            match &row[0] {
                mssql_tds::datatypes::column_values::ColumnValues::String(s) => {
                    assert_eq!(s.to_utf8_string().len(), 5000, "Expected 5000 X characters");
                }
                _ => panic!("Expected String value for LargeColumn"),
            }

            match &row[1] {
                mssql_tds::datatypes::column_values::ColumnValues::String(s) => {
                    assert_eq!(s.to_utf8_string().len(), 5000, "Expected 5000 Y characters");
                }
                _ => panic!("Expected String value for AnotherLargeColumn"),
            }

            match &row[2] {
                mssql_tds::datatypes::column_values::ColumnValues::Int(v) => {
                    assert_eq!(*v, 1, "Expected SmallColumn to be 1");
                }
                _ => panic!("Expected Int value for SmallColumn"),
            }
        }

        assert_eq!(row_count, 1, "Expected exactly 1 row");

        client.close_query().await?;
        Ok(())
    }

    /// Test that verifies multiple queries work after packet size negotiation.
    /// This ensures the buffer state remains consistent across multiple query executions.
    #[tokio::test]
    async fn test_multiple_queries_with_negotiated_packet_size()
    -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        // First query: large data
        let query1 = "SELECT REPLICATE('A', 6000) AS Col1";
        client.execute(query1.to_string(), ()).await?;

        let mut count = 0;
        while let Some(row) = client.next_row().await? {
            count += 1;
            match &row[0] {
                mssql_tds::datatypes::column_values::ColumnValues::String(s) => {
                    assert_eq!(s.to_utf8_string().len(), 6000);
                }
                _ => panic!("Expected String value"),
            }
        }
        assert_eq!(count, 1);
        client.close_query().await?;

        // Second query: even larger data
        let query2 = "SELECT REPLICATE('B', 7000) AS Col1, REPLICATE('C', 7000) AS Col2";
        client.execute(query2.to_string(), ()).await?;

        count = 0;
        while let Some(row) = client.next_row().await? {
            count += 1;
            match &row[0] {
                mssql_tds::datatypes::column_values::ColumnValues::String(s) => {
                    assert_eq!(s.to_utf8_string().len(), 7000);
                }
                _ => panic!("Expected String value"),
            }
            match &row[1] {
                mssql_tds::datatypes::column_values::ColumnValues::String(s) => {
                    assert_eq!(s.to_utf8_string().len(), 7000);
                }
                _ => panic!("Expected String value"),
            }
        }
        assert_eq!(count, 1);
        client.close_query().await?;

        // Third query: small data (verifies buffer works correctly after large data)
        let query3 = "SELECT 42 AS SmallValue";
        client.execute(query3.to_string(), ()).await?;

        count = 0;
        while let Some(row) = client.next_row().await? {
            count += 1;
            match &row[0] {
                mssql_tds::datatypes::column_values::ColumnValues::Int(v) => {
                    assert_eq!(*v, 42);
                }
                _ => panic!("Expected Int value"),
            }
        }
        assert_eq!(count, 1);
        client.close_query().await?;

        Ok(())
    }

    /// Live `DONE_SRVERROR` (MS-TDS 2.2.7.6). On SQL Server 2025 (17.x) a
    /// severity-20 `RAISERROR ... WITH LOG` kills the session and the response
    /// is ERROR(50000, 20), ERROR(2745, 16), ERROR(596, 21), then
    /// DONE(ERROR | SRVERROR). SQL Server sends the flag alongside ERROR tokens
    /// and `DONE_ERROR` here; no reproducible scenario sends it alone, so the
    /// flag-only false-success case is pinned by injected-token unit tests.
    /// Severity 19+ needs sysadmin, so the test is skipped for other logins.
    #[tokio::test]
    async fn test_server_error_done_fails_and_retires_the_connection()
    -> Result<(), Box<dyn std::error::Error>> {
        use tracing::instrument::WithSubscriber;

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(create_context(), &build_tcp_datasource(), None)
            .await?;
        client
            .execute("SELECT IS_SRVROLEMEMBER('sysadmin')".to_string(), ())
            .await?;
        let sysadmin = matches!(
            client.next_row().await?.as_deref(),
            Some([ColumnValues::Int(1)])
        );
        client.close_query().await?;
        if !sysadmin {
            eprintln!("skipping: severity 20 RAISERROR needs a sysadmin login");
            return Ok(());
        }

        let logs = tempfile::NamedTempFile::new()?;
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("off,mssql_tds=warn")
            .without_time()
            .with_ansi(false)
            .with_writer(logs.reopen()?)
            .finish();
        let error = client
            .execute("RAISERROR('severe probe', 20, 1) WITH LOG".to_string(), ())
            .with_subscriber(subscriber)
            .await
            .expect_err("a severity-20 error must fail the request");

        match &error {
            mssql_tds::error::Error::SqlServerError { diagnostics } => {
                assert_eq!(diagnostics.errors[0].number, 50000, "{error}");
                assert_eq!(diagnostics.errors[0].class, 20, "{error}");
            }
            other => panic!("expected the server's errors, got {other:?}"),
        }
        let logs = std::fs::read_to_string(logs.path())?;
        assert!(
            logs.contains("DONE_SRVERROR received; marking connection dead"),
            "the response must carry DONE_SRVERROR: {logs}"
        );
        assert!(client.is_connection_dead());
        assert!(
            client.execute("SELECT 1".to_string(), ()).await.is_err(),
            "the killed session must not be reused"
        );
        Ok(())
    }

    /// SQL Server can return multiple ERROR tokens in a single batch execution.
    /// For example, `RAISERROR` at severity <= 18 doesn't abort the batch, so
    /// two consecutive RAISERRORs produce two ERROR tokens in the stream.
    /// This test verifies that:
    /// 1. The first error is properly surfaced to the caller
    /// 2. The remaining error tokens and DONE(ERROR) tokens are fully drained
    /// 3. The connection remains usable for subsequent queries
    #[tokio::test]
    async fn test_multiple_errors_in_single_batch() -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        // Two RAISERRORs at severity 16 — SQL Server sends:
        //   ERROR("First error") → DONE(ERROR,MORE) → ERROR("Second error") → DONE(ERROR)
        let query = "RAISERROR('First error', 16, 1); RAISERROR('Second error', 16, 1)";

        let result = client.execute(query.to_string(), ()).await;
        assert!(
            result.is_err(),
            "Expected error from batch with multiple RAISERRORs"
        );
        let err = result.unwrap_err();
        let err_msg = format!("{err}");
        assert!(
            err_msg.contains("First error"),
            "Expected first error to be surfaced, got: {err_msg}"
        );
        assert!(
            err_msg.contains("Second error"),
            "Expected second error to be surfaced, got: {err_msg}"
        );

        // Verify multiple errors are collected in the error variant
        if let mssql_tds::error::Error::SqlServerError { diagnostics } = &err {
            let errors = &diagnostics.errors;
            assert_eq!(
                errors.len(),
                2,
                "Expected 2 errors in collection, got {}",
                errors.len()
            );
            assert!(errors[0].message.contains("First error"));
            assert!(errors[1].message.contains("Second error"));
        } else {
            panic!("Expected SqlServerError variant, got: {err:?}");
        }

        // Connection must remain usable after multiple errors
        client.execute("SELECT 1".to_string(), ()).await?;
        let mut row_count = 0;
        while client.next_row().await?.is_some() {
            row_count += 1;
        }
        client.close_query().await?;
        assert_eq!(
            row_count, 1,
            "Expected 1 row from SELECT 1 after error recovery"
        );

        Ok(())
    }

    /// Referencing multiple nonexistent tables in a batch produces multiple errors.
    /// Verifies the stream is properly drained and the connection survives.
    #[tokio::test]
    async fn test_multiple_invalid_object_errors() -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        let query = "SELECT * FROM nonexistent_table_abc_1; SELECT * FROM nonexistent_table_abc_2";

        let result = client.execute(query.to_string(), ()).await;
        assert!(
            result.is_err(),
            "Expected error from referencing nonexistent tables"
        );

        // SQL Server may abort batch after first object-resolution failure,
        // so we may get 1 or 2 errors depending on server behavior.
        if let mssql_tds::error::Error::SqlServerError { diagnostics } = result.unwrap_err() {
            let errors = &diagnostics.errors;
            assert!(!errors.is_empty(), "Expected at least one error");
            assert!(
                errors[0].message.contains("nonexistent_table_abc_1"),
                "Expected first error to reference table_abc_1, got: {}",
                errors[0].message
            );
        } else {
            panic!("Expected SqlServerError variant");
        }

        // Connection must remain usable
        client.execute("SELECT 42 AS val".to_string(), ()).await?;
        let mut row_count = 0;
        while let Some(row) = client.next_row().await? {
            row_count += 1;
            match &row[0] {
                mssql_tds::datatypes::column_values::ColumnValues::Int(v) => {
                    assert_eq!(*v, 42);
                }
                _ => panic!("Expected Int value"),
            }
        }
        client.close_query().await?;
        assert_eq!(
            row_count, 1,
            "Expected 1 row from SELECT 42 after error recovery"
        );

        Ok(())
    }

    /// A batch mixing valid DML with errors: the error must be surfaced and
    /// the connection must survive for a follow-up query.
    #[tokio::test]
    async fn test_error_after_successful_statement_in_batch()
    -> Result<(), Box<dyn std::error::Error>> {
        let context = create_context();

        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        // First statement succeeds (SELECT 1 produces a result set),
        // second statement fails with an error
        let query = "SELECT 1; RAISERROR('Batch error after success', 16, 1)";

        client.execute(query.to_string(), ()).await?;

        // Consume the first result set
        let mut row_count = 0;
        while client.next_row().await?.is_some() {
            row_count += 1;
        }
        assert_eq!(row_count, 1, "Expected 1 row from SELECT 1");

        // Advancing to the next result should hit the error
        let next_result = client.advance_to_rows().await;
        assert!(
            next_result.is_err(),
            "Expected error from RAISERROR after SELECT"
        );

        // Connection must remain usable
        client.execute("SELECT 99 AS val".to_string(), ()).await?;
        let mut row_count2 = 0;
        while client.next_row().await?.is_some() {
            row_count2 += 1;
        }
        client.close_query().await?;
        assert_eq!(
            row_count2, 1,
            "Expected 1 row from SELECT 99 after error recovery"
        );

        Ok(())
    }

    #[tokio::test]
    async fn decode_diverse_server_types() -> mssql_tds::core::TdsResult<()> {
        init_tracing();
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        let query = "SELECT
            CAST(1 AS TINYINT) AS ti,
            CAST(2 AS SMALLINT) AS si,
            CAST(100 AS BIGINT) AS bi,
            CAST(3.14 AS REAL) AS r,
            CAST(2.718 AS FLOAT) AS f,
            CAST(1 AS BIT) AS b,
            CAST('2024-01-15' AS DATE) AS d,
            CAST('12:30:45.1234' AS TIME(4)) AS t4,
            CAST('2024-01-15 12:30:45.12' AS DATETIME2(2)) AS dt2,
            CAST('2024-01-15 12:30:45.1 +05:30' AS DATETIMEOFFSET(1)) AS dto1,
            CAST('2024-01-15 12:30:00' AS SMALLDATETIME) AS sdt,
            CAST(99.95 AS SMALLMONEY) AS sm,
            CAST(12345.6789 AS MONEY) AS m,
            CAST(0xDEAD AS VARBINARY(10)) AS vb,
            CAST(NEWID() AS UNIQUEIDENTIFIER) AS uid"
            .to_string();

        client.execute(query, ()).await?;
        assert!(
            client.on_rows(),
            "expected the result set to be positioned on rows"
        );
        {
            let row = client.next_row().await?.expect("expected a row");
            assert_eq!(row.len(), 15);

            use mssql_tds::datatypes::column_values::ColumnValues;
            assert!(matches!(row[0], ColumnValues::TinyInt(1)));
            assert!(matches!(row[1], ColumnValues::SmallInt(2)));
            assert!(matches!(row[2], ColumnValues::BigInt(100)));
            assert!(matches!(row[3], ColumnValues::Real(_)));
            assert!(matches!(row[4], ColumnValues::Float(_)));
            assert!(matches!(row[5], ColumnValues::Bit(true)));
            assert!(matches!(row[6], ColumnValues::Date(_)));
            assert!(matches!(row[7], ColumnValues::Time(_)));
            assert!(matches!(row[8], ColumnValues::DateTime2(_)));
            assert!(matches!(row[9], ColumnValues::DateTimeOffset(_)));
            assert!(matches!(row[10], ColumnValues::SmallDateTime(_)));
            assert!(matches!(row[11], ColumnValues::SmallMoney(_)));
            assert!(matches!(row[12], ColumnValues::Money(_)));
            assert!(matches!(row[13], ColumnValues::Bytes(_)));
            assert!(matches!(row[14], ColumnValues::Uuid(_)));

            if let ColumnValues::Time(t) = &row[7] {
                assert_eq!(t.scale, 4);
            }
            if let ColumnValues::DateTime2(dt2) = &row[8] {
                assert_eq!(dt2.time.scale, 2);
            }
            if let ColumnValues::DateTimeOffset(dto) = &row[9] {
                assert_eq!(dto.datetime2.time.scale, 1);
                assert_eq!(dto.offset, 330);
            }
        }
        client.close_query().await?;
        Ok(())
    }

    #[tokio::test]
    async fn decode_string_types_with_collation() -> mssql_tds::core::TdsResult<()> {
        init_tracing();
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        let query = "SELECT
            CAST('hello' AS VARCHAR(50)) AS vc,
            CAST(N'world' AS NVARCHAR(50)) AS nvc,
            CAST('fixed' AS CHAR(10)) AS c,
            CAST(N'fixed' AS NCHAR(10)) AS nc"
            .to_string();

        client.execute(query, ()).await?;
        assert!(
            client.on_rows(),
            "expected the result set to be positioned on rows"
        );
        {
            let meta = client.get_metadata().clone();
            let row = client.next_row().await?.expect("expected a row");
            assert_eq!(row.len(), 4);
            for col in &row {
                assert!(matches!(
                    col,
                    mssql_tds::datatypes::column_values::ColumnValues::String(_)
                ));
            }
            for m in &meta {
                if m.column_name == "vc" || m.column_name == "nvc" {
                    assert!(
                        m.get_collation().is_some(),
                        "collation missing for {}",
                        m.column_name
                    );
                }
            }
        }
        client.close_query().await?;
        Ok(())
    }

    #[tokio::test]
    async fn decode_decimal_precision_scale() -> mssql_tds::core::TdsResult<()> {
        init_tracing();
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        let query = "SELECT
            CAST(123.456 AS DECIMAL(10,3)) AS d1,
            CAST(99999.99 AS NUMERIC(18,2)) AS n1,
            CAST(0.000001 AS DECIMAL(38,6)) AS d2"
            .to_string();

        client.execute(query, ()).await?;
        assert!(
            client.on_rows(),
            "expected the result set to be positioned on rows"
        );
        {
            let row = client.next_row().await?.expect("expected a row");
            assert_eq!(row.len(), 3);
            for col in &row {
                use mssql_tds::datatypes::column_values::ColumnValues;
                assert!(
                    matches!(col, ColumnValues::Decimal(_) | ColumnValues::Numeric(_)),
                    "Expected Decimal/Numeric, got {col:?}"
                );
            }
        }
        client.close_query().await?;
        Ok(())
    }

    #[tokio::test]
    async fn decode_plp_types() -> mssql_tds::core::TdsResult<()> {
        init_tracing();
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        let large = "Z".repeat(20_000);
        let query = format!(
            "SELECT
            CAST('{large}' AS NVARCHAR(MAX)) AS nvm,
            CAST('{large}' AS VARCHAR(MAX)) AS vm,
            CAST(0xDEADBEEF AS VARBINARY(MAX)) AS vbm,
            CAST('<r>1</r>' AS XML) AS x"
        );

        client.execute(query, ()).await?;
        assert!(
            client.on_rows(),
            "expected the result set to be positioned on rows"
        );
        {
            let row = client.next_row().await?.expect("expected a row");
            assert_eq!(row.len(), 4);
            use mssql_tds::datatypes::column_values::ColumnValues;
            match &row[0] {
                ColumnValues::String(s) => assert_eq!(s.to_utf8_string().len(), 20_000),
                other => panic!("Expected String for nvarchar(max), got {other:?}"),
            }
            match &row[1] {
                ColumnValues::String(s) => assert_eq!(s.to_utf8_string().len(), 20_000),
                other => panic!("Expected String for varchar(max), got {other:?}"),
            }
            assert!(matches!(row[2], ColumnValues::Bytes(_)));
            assert!(matches!(row[3], ColumnValues::Xml(_)));
        }
        client.close_query().await?;
        Ok(())
    }

    #[tokio::test]
    async fn sparse_two_rows_column_2_then_4_non_plp_then_plp() -> mssql_tds::core::TdsResult<()> {
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        let query = "
            SELECT
                CAST(1 AS INT) AS c1,
                CAST(N'row1-c2' AS NVARCHAR(100)) AS c2,
                CAST(3 AS INT) AS c3,
                CAST(REPLICATE(CAST('A' AS VARCHAR(MAX)), 9000) AS VARBINARY(MAX)) AS c4,
                CAST(5 AS INT) AS c5
            UNION ALL
            SELECT
                CAST(11 AS INT) AS c1,
                CAST(N'row2-c2' AS NVARCHAR(100)) AS c2,
                CAST(13 AS INT) AS c3,
                CAST(REPLICATE(CAST('B' AS VARCHAR(MAX)), 9000) AS VARBINARY(MAX)) AS c4,
                CAST(15 AS INT) AS c5
        "
        .to_string();
        client.execute(query, ()).await?;

        assert!(
            client.on_rows(),
            "expected the result set to be positioned on rows"
        );
        {
            // Row 1: position, then pull c2 (0-based 1) and c4 (0-based 3, PLP).
            assert!(client.next_row_cursor().await?);
            let c2 = client.read_row_column(1).await?;
            assert!(matches!(
                &c2,
                CursorColumn::Value { value: ColumnValues::String(s), .. } if s.to_utf8_string() == "row1-c2"
            ));
            assert!(matches!(
                client.read_row_column(3).await?,
                CursorColumn::PlpStreaming { collation: None }
            ));

            let mut buf = [0u8; 2048];
            let mut first_row_c4 = Vec::new();
            loop {
                let chunk = client.read_active_plp_chunk(&mut buf).await?;
                first_row_c4.extend_from_slice(&buf[..chunk.read]);
                if chunk.reached_end {
                    break;
                }
                assert!(
                    chunk.read > 0,
                    "Expected progress while draining first-row c4"
                );
            }
            assert_eq!(first_row_c4.len(), 9000);
            assert!(first_row_c4.iter().all(|b| *b == b'A'));

            // Row 2: advancing drains row1's remaining columns automatically.
            assert!(client.next_row_cursor().await?);
            let c2b = client.read_row_column(1).await?;
            assert!(matches!(
                &c2b,
                CursorColumn::Value { value: ColumnValues::String(s), .. } if s.to_utf8_string() == "row2-c2"
            ));
            assert!(matches!(
                client.read_row_column(3).await?,
                CursorColumn::PlpStreaming { collation: None }
            ));

            let mut second_row_c4 = Vec::new();
            loop {
                let chunk = client.read_active_plp_chunk(&mut buf).await?;
                second_row_c4.extend_from_slice(&buf[..chunk.read]);
                if chunk.reached_end {
                    break;
                }
                assert!(
                    chunk.read > 0,
                    "Expected progress while draining second-row c4"
                );
            }
            assert_eq!(second_row_c4.len(), 9000);
            assert!(second_row_c4.iter().all(|b| *b == b'B'));

            // No third row: advancing drains row2's tail and reaches end-of-set.
            assert!(!client.next_row_cursor().await?);
        }

        client.close_query().await?;
        Ok(())
    }

    /// A `sql_variant` value's declared base type is only on the wire — `varchar`
    /// and `nvarchar` both decode to `ColumnValues::String`, so the value alone
    /// cannot distinguish them. The variant is the *second* column so a base type
    /// captured for it cannot be mistaken for column 0's, and the rows differ so
    /// the base is proven to be re-read per row rather than latched.
    #[tokio::test]
    async fn read_row_column_reports_the_variant_base_type() -> mssql_tds::core::TdsResult<()> {
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        let query = "
            SELECT CAST(1 AS INT) AS c1, CAST(CAST('abc' AS VARCHAR(10)) AS SQL_VARIANT) AS c2
            UNION ALL
            SELECT CAST(2 AS INT), CAST(CAST(N'xyz' AS NVARCHAR(10)) AS SQL_VARIANT)
            UNION ALL
            SELECT CAST(3 AS INT), CAST(NULL AS SQL_VARIANT)
        "
        .to_string();
        client.execute(query, ()).await?;
        assert!(client.on_rows());

        // Row 1: varchar under the variant.
        assert!(client.next_row_cursor().await?);
        assert_eq!(
            client.read_row_column(0).await?,
            CursorColumn::Value {
                value: ColumnValues::Int(1),
                variant_base: None
            },
            "a non-variant column has no base type"
        );
        match client.read_row_column(1).await? {
            CursorColumn::Value {
                value: ColumnValues::String(s),
                variant_base,
            } => {
                assert_eq!(s.to_utf8_string(), "abc");
                assert_eq!(variant_base, Some(TdsDataType::BigVarChar));
            }
            other => panic!("expected a varchar variant, got {other:?}"),
        }

        // Row 2: nvarchar decodes to the same ColumnValues shape as row 1, so
        // only the base type tells them apart.
        assert!(client.next_row_cursor().await?);
        assert_eq!(
            client.read_row_column(0).await?,
            CursorColumn::Value {
                value: ColumnValues::Int(2),
                variant_base: None
            }
        );
        match client.read_row_column(1).await? {
            CursorColumn::Value {
                value: ColumnValues::String(s),
                variant_base,
            } => {
                assert_eq!(s.to_utf8_string(), "xyz");
                assert_eq!(variant_base, Some(TdsDataType::NVarChar));
            }
            other => panic!("expected an nvarchar variant, got {other:?}"),
        }

        // Row 3: a NULL variant carries no base type, and must not report the
        // previous row's.
        assert!(client.next_row_cursor().await?);
        assert_eq!(
            client.read_row_column(1).await?,
            CursorColumn::Value {
                value: ColumnValues::Null,
                variant_base: None
            },
            "a NULL variant has no base type to report"
        );

        assert!(!client.next_row_cursor().await?);
        Ok(())
    }

    #[tokio::test]
    async fn sparse_two_rows_nbcrow_column_1_then_2_plp_pause_and_resume()
    -> mssql_tds::core::TdsResult<()> {
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        // Nullable c1 forces NBCROW token emission; c2 is PLP payload.
        let query = "
            SELECT
                CAST(NULL AS INT) AS c1,
                CAST(REPLICATE(CAST('A' AS VARCHAR(MAX)), 9000) AS VARBINARY(MAX)) AS c2,
                CAST(103 AS INT) AS c3
            UNION ALL
            SELECT
                CAST(NULL AS INT) AS c1,
                CAST(REPLICATE(CAST('B' AS VARCHAR(MAX)), 9000) AS VARBINARY(MAX)) AS c2,
                CAST(203 AS INT) AS c3
        "
        .to_string();
        client.execute(query, ()).await?;

        assert!(
            client.on_rows(),
            "expected the result set to be positioned on rows"
        );
        {
            // Row 1: c1 (0-based 0) is NULL (NBCROW), c2 (0-based 1) is PLP.
            assert!(client.next_row_cursor().await?);
            assert_eq!(
                client.read_row_column(0).await?,
                CursorColumn::Value {
                    value: ColumnValues::Null,
                    variant_base: None
                }
            );
            assert!(matches!(
                client.read_row_column(1).await?,
                CursorColumn::PlpStreaming { collation: None }
            ));

            let mut buf = [0u8; 2048];
            let mut first_row_c2 = Vec::new();
            loop {
                let chunk = client.read_active_plp_chunk(&mut buf).await?;
                first_row_c2.extend_from_slice(&buf[..chunk.read]);
                if chunk.reached_end {
                    break;
                }
                assert!(
                    chunk.read > 0,
                    "Expected progress while draining first-row c2"
                );
            }
            assert_eq!(first_row_c2.len(), 9000);
            assert!(first_row_c2.iter().all(|b| *b == b'A'));

            // Row 2.
            assert!(client.next_row_cursor().await?);
            assert_eq!(
                client.read_row_column(0).await?,
                CursorColumn::Value {
                    value: ColumnValues::Null,
                    variant_base: None
                }
            );
            assert!(matches!(
                client.read_row_column(1).await?,
                CursorColumn::PlpStreaming { collation: None }
            ));

            let mut second_row_c2 = Vec::new();
            loop {
                let chunk = client.read_active_plp_chunk(&mut buf).await?;
                second_row_c2.extend_from_slice(&buf[..chunk.read]);
                if chunk.reached_end {
                    break;
                }
                assert!(
                    chunk.read > 0,
                    "Expected progress while draining second-row c2"
                );
            }
            assert_eq!(second_row_c2.len(), 9000);
            assert!(second_row_c2.iter().all(|b| *b == b'B'));

            assert!(!client.next_row_cursor().await?);
        }

        client.close_query().await?;
        Ok(())
    }
    #[tokio::test]
    async fn sparse_two_rows_column_2_then_4_plp_then_non_plp() -> mssql_tds::core::TdsResult<()> {
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        let query = "
            SELECT
                CAST(21 AS INT) AS c1,
                CAST(REPLICATE(CAST(N'X' AS NVARCHAR(MAX)), 9000) AS NVARCHAR(MAX)) AS c2,
                CAST(23 AS INT) AS c3,
                CAST(24 AS INT) AS c4,
                CAST(25 AS INT) AS c5
            UNION ALL
            SELECT
                CAST(31 AS INT) AS c1,
                CAST(REPLICATE(CAST(N'Y' AS NVARCHAR(MAX)), 9000) AS NVARCHAR(MAX)) AS c2,
                CAST(33 AS INT) AS c3,
                CAST(34 AS INT) AS c4,
                CAST(35 AS INT) AS c5
        "
        .to_string();
        client.execute(query, ()).await?;

        assert!(
            client.on_rows(),
            "expected the result set to be positioned on rows"
        );
        {
            // Row 1: c2 (0-based 1) is PLP nvarchar(max), then c4 (0-based 3) INT.
            assert!(client.next_row_cursor().await?);
            assert!(matches!(
                client.read_row_column(1).await?,
                CursorColumn::PlpStreaming { collation: Some(_) }
            ));

            let mut buf = [0u8; 2048];
            let mut first_row_c2 = Vec::new();
            loop {
                let chunk = client.read_active_plp_chunk(&mut buf).await?;
                first_row_c2.extend_from_slice(&buf[..chunk.read]);
                if chunk.reached_end {
                    break;
                }
                assert!(
                    chunk.read > 0,
                    "Expected progress while draining first-row c2"
                );
            }
            assert_eq!(first_row_c2.len(), 18_000);
            assert!(
                first_row_c2
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|c| *c == [b'X', 0])
            );

            let c4 = client.read_row_column(3).await?;
            assert_eq!(
                c4,
                CursorColumn::Value {
                    value: ColumnValues::Int(24),
                    variant_base: None
                }
            );

            // Row 2.
            assert!(client.next_row_cursor().await?);
            assert!(matches!(
                client.read_row_column(1).await?,
                CursorColumn::PlpStreaming { collation: Some(_) }
            ));

            let mut second_row_c2 = Vec::new();
            loop {
                let chunk = client.read_active_plp_chunk(&mut buf).await?;
                second_row_c2.extend_from_slice(&buf[..chunk.read]);
                if chunk.reached_end {
                    break;
                }
                assert!(
                    chunk.read > 0,
                    "Expected progress while draining second-row c2"
                );
            }
            assert_eq!(second_row_c2.len(), 18_000);
            assert!(
                second_row_c2
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|c| *c == [b'Y', 0])
            );

            let c4b = client.read_row_column(3).await?;
            assert_eq!(
                c4b,
                CursorColumn::Value {
                    value: ColumnValues::Int(34),
                    variant_base: None
                }
            );

            assert!(!client.next_row_cursor().await?);
        }

        client.close_query().await?;
        Ok(())
    }

    // Positions on each row without pulling any column, so advancing drains the
    // whole row through `DiscardRowWriter`. The drain path decodes every
    // non-PLP column into the discard sink, exercising its `write_*` methods
    // across a broad spread of fixed- and variable-length types.
    #[tokio::test]
    async fn drain_row_with_diverse_types_via_discard_writer() -> mssql_tds::core::TdsResult<()> {
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        let row = "
            SELECT
                CAST(NULL AS INT)                         AS c_null,
                CAST(1 AS BIT)                            AS c_bit,
                CAST(2 AS TINYINT)                        AS c_tinyint,
                CAST(3 AS SMALLINT)                       AS c_smallint,
                CAST(4 AS INT)                            AS c_int,
                CAST(5 AS BIGINT)                         AS c_bigint,
                CAST(1.5 AS REAL)                         AS c_real,
                CAST(2.5 AS FLOAT)                        AS c_float,
                CAST(N'txt' AS NVARCHAR(50))              AS c_nvarchar,
                CAST(0x0102 AS VARBINARY(50))             AS c_varbinary,
                CAST(12.34 AS DECIMAL(10,2))              AS c_decimal,
                CAST(56.78 AS NUMERIC(18,4))              AS c_numeric,
                CAST('2020-01-02' AS DATE)                AS c_date,
                CAST('12:34:56' AS TIME)                  AS c_time,
                CAST('2020-01-02 12:34:56' AS DATETIME)   AS c_datetime,
                CAST('2020-01-02 12:34' AS SMALLDATETIME) AS c_smalldatetime,
                CAST('2020-01-02 12:34:56.123' AS DATETIME2)       AS c_datetime2,
                CAST('2020-01-02 12:34:56 +05:30' AS DATETIMEOFFSET) AS c_dto,
                CAST(123.45 AS MONEY)                     AS c_money,
                CAST(6.78 AS SMALLMONEY)                  AS c_smallmoney,
                CAST('6F9619FF-8B86-D011-B42D-00C04FC964FF' AS UNIQUEIDENTIFIER) AS c_uuid";
        let query = format!("{row} UNION ALL {row}");
        client.execute(query, ()).await?;

        assert!(client.on_rows(), "Expected a resultset");
        // Position both rows and advance without pulling any column, forcing
        // each row's columns to drain through the discard sink.
        assert!(client.next_row_cursor().await?);
        assert!(client.next_row_cursor().await?);
        assert!(!client.next_row_cursor().await?);

        client.close_query().await?;
        Ok(())
    }

    // Pulling a column index at or beyond the row's column count must be
    // rejected without consuming the row, and the cursor must stay usable so a
    // subsequent in-range pull still succeeds.
    #[tokio::test]
    async fn read_row_column_out_of_range_is_rejected() -> mssql_tds::core::TdsResult<()> {
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        client
            .execute(
                "SELECT CAST(10 AS INT) AS c1, CAST(20 AS INT) AS c2".to_string(),
                (),
            )
            .await?;

        assert!(client.on_rows(), "Expected a resultset");
        assert!(client.next_row_cursor().await?);

        // Two columns (0, 1); index 2 is out of range.
        assert!(
            client.read_row_column(2).await.is_err(),
            "Out-of-range column pull should error"
        );

        // Cursor re-parked: a valid pull still returns the column value.
        assert_eq!(
            client.read_row_column(0).await?,
            CursorColumn::Value {
                value: ColumnValues::Int(10),
                variant_base: None
            }
        );

        assert!(!client.next_row_cursor().await?);

        client.close_query().await?;
        Ok(())
    }

    // Pulling a column that precedes the cursor's current position is a
    // forward-only violation: its bytes are already gone, so the pull reports
    // AlreadyConsumed and leaves the cursor where it is for a later valid pull.
    #[tokio::test]
    async fn read_row_column_backward_reports_already_consumed() -> mssql_tds::core::TdsResult<()> {
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        client
            .execute(
                "SELECT CAST(10 AS INT) AS c1, CAST(20 AS INT) AS c2, CAST(30 AS INT) AS c3"
                    .to_string(),
                (),
            )
            .await?;

        assert!(client.on_rows(), "Expected a resultset");
        assert!(client.next_row_cursor().await?);

        // Pull the middle column c2 (0-based 1); the cursor pauses at c3, so
        // the row stays paused (not fully consumed).
        assert_eq!(
            client.read_row_column(1).await?,
            CursorColumn::Value {
                value: ColumnValues::Int(20),
                variant_base: None
            }
        );

        // c1 (0-based 0) is now behind the cursor: forward-only violation.
        assert_eq!(
            client.read_row_column(0).await?,
            CursorColumn::AlreadyConsumed
        );

        assert!(!client.next_row_cursor().await?);

        client.close_query().await?;
        Ok(())
    }

    // Reading a row's *last* column advances the cursor to idle: the row is no
    // longer positioned, so a subsequent out-of-range or backward pull reports
    // `RowEnded` rather than erroring or reporting `AlreadyConsumed`. The ODBC
    // layer, which needs to reject a rewind past the last column, tracks the
    // last-read column itself instead of relying on this tds-level distinction.
    #[tokio::test]
    async fn read_row_column_after_last_column_reports_row_ended() -> mssql_tds::core::TdsResult<()>
    {
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        client
            .execute(
                "SELECT CAST(10 AS INT) AS c1, CAST(20 AS INT) AS c2".to_string(),
                (),
            )
            .await?;

        assert!(client.on_rows(), "Expected a resultset");
        assert!(client.next_row_cursor().await?);

        // Read the last column (0-based 1); the cursor advances to idle.
        assert_eq!(
            client.read_row_column(1).await?,
            CursorColumn::Value {
                value: ColumnValues::Int(20),
                variant_base: None
            }
        );

        // Out-of-range and backward pulls both collapse to RowEnded once idle.
        assert_eq!(client.read_row_column(2).await?, CursorColumn::RowEnded);
        assert_eq!(client.read_row_column(0).await?, CursorColumn::RowEnded);

        // No further row is positioned.
        assert!(!client.next_row_cursor().await?);

        client.close_query().await?;
        Ok(())
    }

    /// Pins the `Idle` arm of `read_row_column`: once the result set is drained
    /// (no row positioned), every pull — in range, out of range, or backward —
    /// reports `RowEnded`.
    #[tokio::test]
    async fn read_row_column_when_idle_reports_row_ended() -> mssql_tds::core::TdsResult<()> {
        let context = create_context();
        let provider = TdsConnectionProvider {};
        let mut client = provider
            .create_client(context, &build_tcp_datasource(), None)
            .await?;

        client
            .execute("SELECT CAST(10 AS INT) AS c1".to_string(), ())
            .await?;

        assert!(client.on_rows(), "Expected a resultset");
        // Drain the single-row result set without ever pulling a column, so the
        // state machine lands in `Idle`.
        assert!(client.next_row_cursor().await?);
        assert!(!client.next_row_cursor().await?);

        // In-range, out-of-range and backward pulls all collapse to `RowEnded`
        // once idle — no error, no `AlreadyConsumed`.
        assert_eq!(client.read_row_column(0).await?, CursorColumn::RowEnded);
        assert_eq!(client.read_row_column(5).await?, CursorColumn::RowEnded);

        client.close_query().await?;
        Ok(())
    }
}
