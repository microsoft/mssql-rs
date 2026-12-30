// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(test)]
mod common;

mod rpc_results {
    use crate::common::{begin_connection, build_tcp_datasource, get_scalar_value, init_tracing};
    use mssql_tds::connection::tds_client::{
        PreparedStatement, ResultSet, StatementId, StatementResult, TdsClient,
    };
    use mssql_tds::datatypes::column_values::{ColumnValues, SqlDateTime2, SqlTime};
    use mssql_tds::datatypes::decoder::DecimalParts;
    use mssql_tds::datatypes::sql_string::SqlString;
    use mssql_tds::datatypes::sqltypes::SqlType;
    use mssql_tds::error::Error;
    use mssql_tds::{
        core::TdsResult,
        message::parameters::rpc_parameters::{RpcParameter, StatusFlags},
        token::tokenitems::ReturnValueStatus,
    };
    use uuid::Uuid;

    #[ctor::ctor]
    fn init() {
        init_tracing();
    }

    #[tokio::test]
    async fn test_stored_proc() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;

        // Create a query to setup the stored procedure. This will be a Sql Batch execution.
        let stored_procedure_setup_query = "CREATE PROCEDURE #TempScrollProc
                @InputInt INT,
                @OutputInt INT OUTPUT
            AS
            BEGIN
                SET @OutputInt = @InputInt;
            END;";

        // This should setup the temp stored procedure on this connection.
        execute_non_query(&mut connection, stored_procedure_setup_query.to_string())
            .await
            .unwrap();

        // Do the actual test of the stored procedure.
        let param_value = SqlType::Int(Some(45612));
        let param1 = RpcParameter::new(Some("@InputInt".into()), StatusFlags::NONE, param_value);

        let param2 = RpcParameter::new(
            Some("@OutputInt".into()),
            StatusFlags::BY_REF_VALUE, // Output parameter
            SqlType::Int(None),        // This is an output parameter. Set to null.
        );

        let named_parameters = vec![param1, param2];

        let stored_procedure_query = "#TempScrollProc";

        connection
            .execute_stored_procedure(
                stored_procedure_query.to_string(),
                None,
                Some(named_parameters),
                (),
            )
            .await
            .unwrap();

        // Drain to the end of the batch so the output-parameter RETURNVALUE
        // tokens are collected (they arrive after the proc body's statements).
        connection.advance_to_rows().await.unwrap();

        let returned_parameters = connection.get_return_values();
        assert_eq!(returned_parameters.len(), 1);
        let returned_parameter = returned_parameters.first().unwrap();
        assert_eq!(returned_parameter.param_name, "@OutputInt".to_string());
        assert_eq!(returned_parameter.value, ColumnValues::Int(45612));
        assert_eq!(returned_parameter.status, ReturnValueStatus::OutputParam);
    }

    #[tokio::test]
    async fn test_stored_proc_stream_results() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;

        // Create a query to setup the stored procedure. This will be a Sql Batch execution.
        let stored_procedure_setup_query = "CREATE PROCEDURE #TempScrollProc
                @InputInt INT,
                @OutputInt INT OUTPUT
            AS
            BEGIN
                SET @OutputInt = @InputInt;
            END;";

        // This should setup the temp stored procedure on this connection.
        execute_non_query(&mut connection, stored_procedure_setup_query.to_string())
            .await
            .unwrap();

        // Do the actual test of the stored procedure.
        let param_value = SqlType::Int(Some(45612));
        let param1 = RpcParameter::new(Some("@InputInt".into()), StatusFlags::NONE, param_value);

        let param2 = RpcParameter::new(
            Some("@OutputInt".into()),
            StatusFlags::BY_REF_VALUE, // Output parameter
            SqlType::Int(None),        // This is an output parameter. Set to null.
        );

        let named_parameters = vec![param1, param2];

        let stored_procedure_query = "#TempScrollProc";

        connection
            .execute_stored_procedure(
                stored_procedure_query.to_string(),
                None,
                Some(named_parameters),
                (),
            )
            .await
            .unwrap();

        // Drain all result sets
        loop {
            if connection.on_rows() {
                while connection.next_row().await.unwrap().is_some() {}
            }
            if !connection.advance_to_rows().await.unwrap() {
                break;
            }
        }

        let return_values = connection.get_return_values();
        assert_eq!(return_values.len(), 1);
        let returned_parameter = return_values.first().unwrap();
        assert_eq!(returned_parameter.param_name, "@OutputInt".to_string());
        assert_eq!(returned_parameter.value, ColumnValues::Int(45612));
        assert_eq!(returned_parameter.status, ReturnValueStatus::OutputParam);
    }

    /// Non-ASCII parameter names travel as B_VARCHARs counted in UTF-16 units
    /// (issue #1175). A UTF-8 byte count made the server read past `@é` and
    /// fail with error 8009.
    #[tokio::test]
    async fn test_stored_proc_non_ascii_parameter_names() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;

        execute_non_query(
            &mut connection,
            "CREATE PROCEDURE #NonAsciiParamNames
                @é INT,
                @résultat INT OUTPUT
            AS
            BEGIN
                SET @résultat = @é + 1;
            END;"
                .to_string(),
        )
        .await
        .unwrap();

        let params = vec![
            RpcParameter::new(Some("@é".into()), StatusFlags::NONE, SqlType::Int(Some(41))),
            RpcParameter::new(
                Some("@résultat".into()),
                StatusFlags::BY_REF_VALUE,
                SqlType::Int(None),
            ),
        ];
        connection
            .execute_stored_procedure("#NonAsciiParamNames".to_string(), None, Some(params), ())
            .await
            .unwrap();
        connection.advance_to_rows().await.unwrap();

        let returned = connection.get_return_values();
        assert_eq!(returned.len(), 1);
        assert_eq!(returned[0].param_name, "@résultat");
        assert_eq!(returned[0].value, ColumnValues::Int(42));
        assert_eq!(returned[0].status, ReturnValueStatus::OutputParam);
    }

    /// The parameter-name bound is 128 UTF-16 units, not 255 UTF-8 bytes
    /// (issue #1175): a 128-unit name of 382 UTF-8 bytes reaches the server,
    /// and a 129-unit name, which SQL Server rejects with error 8005, fails
    /// locally and leaves the connection usable.
    #[tokio::test]
    async fn test_stored_proc_parameter_name_length_bound() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;
        let max_name = format!("@{}", "名".repeat(127));
        assert_eq!(max_name.encode_utf16().count(), 128);
        assert!(max_name.len() > 255);

        execute_non_query(
            &mut connection,
            format!(
                "CREATE PROCEDURE #MaxParamName
                    {max_name} INT,
                    @r INT OUTPUT
                AS
                BEGIN
                    SET @r = {max_name} + 1;
                END;"
            ),
        )
        .await
        .unwrap();

        let params = vec![
            RpcParameter::new(
                Some(max_name.clone().into()),
                StatusFlags::NONE,
                SqlType::Int(Some(41)),
            ),
            RpcParameter::new(
                Some("@r".into()),
                StatusFlags::BY_REF_VALUE,
                SqlType::Int(None),
            ),
        ];
        connection
            .execute_stored_procedure("#MaxParamName".to_string(), None, Some(params), ())
            .await
            .unwrap();
        connection.advance_to_rows().await.unwrap();
        let returned = connection.get_return_values();
        assert_eq!(returned.len(), 1);
        assert_eq!(returned[0].value, ColumnValues::Int(42));

        let over_name = format!("@{}", "名".repeat(128));
        let result = connection
            .execute_stored_procedure(
                "#MaxParamName".to_string(),
                None,
                Some(vec![RpcParameter::new(
                    Some(over_name.into()),
                    StatusFlags::NONE,
                    SqlType::Int(Some(41)),
                )]),
                (),
            )
            .await;
        assert!(
            matches!(&result, Err(Error::UsageError(m)) if m.contains("too long")),
            "{:?}",
            result.err()
        );

        connection
            .execute("SELECT 7".to_string(), ())
            .await
            .unwrap();
        assert_eq!(
            get_scalar_value(&mut connection).await.unwrap(),
            Some(ColumnValues::Int(7))
        );
    }

    #[tokio::test]
    async fn test_sp_execute_sql_multi_param() {
        let query = "select name from sys.databases where database_id = @database_id and compatibility_level > @compat_level";
        let database_id_param = RpcParameter::new(
            Some("@database_id".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        );

        let compat_level_param = RpcParameter::new(
            Some("@compat_level".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(100)),
        );

        let mut connection = begin_connection(&build_tcp_datasource()).await;

        let named_parameters = vec![database_id_param, compat_level_param];

        connection
            .execute_sp_executesql(query.to_string(), named_parameters, ())
            .await
            .unwrap();

        let scalar_value = get_scalar_value(&mut connection).await.unwrap();

        if let Some(ColumnValues::String(value)) = scalar_value {
            assert_eq!(value.to_utf8_string(), "master".to_string());
        } else {
            unreachable!("Expected a string value");
        }
    }

    #[tokio::test]
    async fn test_sp_execute_sql_single_param() {
        let query = "select name from sys.databases where database_id = @database_id";
        let database_id_param = RpcParameter::new(
            Some("@database_id".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        );

        let mut connection = begin_connection(&build_tcp_datasource()).await;

        let named_parameters = vec![database_id_param];

        connection
            .execute_sp_executesql(query.to_string(), named_parameters, ())
            .await
            .unwrap();

        let scalar_value = get_scalar_value(&mut connection).await.unwrap();

        if let Some(ColumnValues::String(value)) = scalar_value {
            assert_eq!(value.to_utf8_string(), "master".to_string());
        } else {
            unreachable!("Expected a string value");
        }
    }

    #[tokio::test]
    async fn test_sp_executesql_completion_tail_releases_batch() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;
        let parameter = RpcParameter::new(
            Some("@P1".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(42)),
        );

        let result = connection
            .execute_sp_executesql("SELECT @P1".to_string(), vec![parameter], ())
            .await
            .unwrap();
        assert!(matches!(result, StatementResult::Rows));
        assert!(matches!(
            connection.next_row().await.unwrap().as_deref(),
            Some([ColumnValues::Int(42)])
        ));

        assert!(!connection.peek_past_current_row().await.unwrap());
        assert!(
            connection.has_open_batch(),
            "the RPC completion tail remains"
        );
        assert!(connection.complete_current_result().await.unwrap());
        assert!(!connection.has_open_batch());

        let result = connection
            .execute("SELECT 7".to_string(), ())
            .await
            .unwrap();
        assert!(matches!(result, StatementResult::Rows));
        assert!(matches!(
            get_scalar_value(&mut connection).await.unwrap(),
            Some(ColumnValues::Int(7))
        ));
    }

    #[tokio::test]
    async fn test_execute_prepared_completion_captures_handle_for_reuse() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;
        let mut statement = PreparedStatement::new("SELECT @P1");
        let mut orphaned = None;
        let make_parameter = || {
            RpcParameter::new(
                Some("@P1".into()),
                StatusFlags::NONE,
                SqlType::Int(Some(42)),
            )
        };

        for _ in 0..2 {
            let result = connection
                .execute_prepared(&mut statement, vec![make_parameter()], &mut orphaned, ())
                .await
                .unwrap();
            assert!(matches!(result, StatementResult::Rows));
            assert!(matches!(
                connection.next_row().await.unwrap().as_deref(),
                Some([ColumnValues::Int(42)])
            ));
            assert!(!connection.peek_past_current_row().await.unwrap());
            assert!(connection.complete_current_result().await.unwrap());
            assert!(!connection.has_open_batch());
            assert!(statement.id().is_some());
        }

        connection
            .unprepare(statement.id().unwrap(), ())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_prepared_completion_preserves_next_result_set() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;
        let mut statement = PreparedStatement::new("SELECT @P1; SELECT @P1 + 1");
        let mut orphaned = None;
        let parameter = RpcParameter::new(
            Some("@P1".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(42)),
        );

        let result = connection
            .execute_prepared(&mut statement, vec![parameter], &mut orphaned, ())
            .await
            .unwrap();
        assert!(matches!(result, StatementResult::Rows));
        assert!(matches!(
            connection.next_row().await.unwrap().as_deref(),
            Some([ColumnValues::Int(42)])
        ));

        assert!(!connection.peek_past_current_row().await.unwrap());
        assert!(!connection.complete_current_result().await.unwrap());
        assert!(connection.has_open_batch());
        assert!(matches!(
            connection.advance().await.unwrap(),
            StatementResult::Rows
        ));
        assert!(matches!(
            connection.next_row().await.unwrap().as_deref(),
            Some([ColumnValues::Int(43)])
        ));
        assert!(!connection.peek_past_current_row().await.unwrap());
        assert!(connection.complete_current_result().await.unwrap());
        assert!(!connection.has_open_batch());

        connection
            .unprepare(statement.id().unwrap(), ())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_sp_prepare_and_unprepare_multi_param() {
        let query = "select name from sys.databases where database_id = @database_id and compatibility_level > @compat_level";
        let database_id_param = RpcParameter::new(
            Some("@database_id".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        );

        let compat_level_param = RpcParameter::new(
            Some("@compat_level".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(100)),
        );

        let mut connection = begin_connection(&build_tcp_datasource()).await;

        let named_parameters = vec![database_id_param, compat_level_param];

        let statement = connection
            .execute_sp_prepare_for_test(query.to_string(), named_parameters, ())
            .await
            .unwrap();

        // This should simply complete and be successful.
        let result = connection
            .execute_sp_unprepare_for_test(statement, ())
            .await;
        assert!(result.is_ok());
    }

    /// Issue #38 regression: preparing a statement that references a non-int
    /// named parameter (here `@db_name nvarchar(6)`) used to fail with
    /// `ProtocolError("Expected an integer value")` because
    /// `execute_sp_prepare` was forwarding user values onto an RPC whose
    /// signature does not accept them. After the fix the prepare succeeds
    /// and a positive handle is returned.
    #[tokio::test]
    async fn test_sp_prepare_with_named_nvarchar_param_succeeds() {
        let query = "select name from sys.databases where name = @db_name";
        let db_name_param = RpcParameter::new(
            Some("@db_name".into()),
            StatusFlags::NONE,
            SqlType::NVarchar(
                Some(SqlString::from_utf8_string("master".to_string())),
                6_u16,
            ),
        );

        let mut connection = begin_connection(&build_tcp_datasource()).await;

        let statement = connection
            .execute_sp_prepare_for_test(query.to_string(), vec![db_name_param], ())
            .await
            .expect("sp_prepare should succeed for an NVARCHAR-parameterized statement");

        assert!(
            connection
                .prepared_handle_for_test(statement)
                .is_some_and(|handle| handle > 0),
            "expected a positive prepared statement handle"
        );

        connection
            .execute_sp_unprepare_for_test(statement, ())
            .await
            .expect("sp_unprepare should succeed");
    }

    /// Mirrors `test_sp_prepare_surfaces_server_error_on_invalid_sql` for the
    /// `sp_unprepare` path: passing a handle that was never produced by
    /// `sp_prepare` makes the server return msg 8179 ("Could not find prepared
    /// statement with handle ..."). After the Issue #38 fix sweep, those
    /// drained errors are surfaced as `Error::SqlServerError` instead of being
    /// silently discarded.
    #[tokio::test]
    async fn test_sp_unprepare_surfaces_server_error_on_invalid_handle() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;

        // Handle 0 was never prepared; seed it so the RPC actually goes out.
        let statement = connection.register_prepared_handle_for_test(0);
        let res = connection
            .execute_sp_unprepare_for_test(statement, ())
            .await;

        match res {
            Ok(()) => panic!("Expected sp_unprepare to fail for handle 0"),
            Err(Error::SqlServerError { diagnostics }) => {
                assert!(
                    diagnostics
                        .errors
                        .iter()
                        .any(|e| e.number != 0 && !e.message.is_empty()),
                    "expected at least one populated server error, got: {:?}",
                    diagnostics.errors,
                );
            }
            Err(other) => panic!(
                "Expected SqlServerError carrying the server diagnostic, got: {}",
                other
            ),
        }
    }

    /// Verifies the diagnostics improvement that landed with the Issue #38
    /// fix: when the server returns an ERROR token during `sp_prepare`, the
    /// call surfaces it as `Error::SqlServerError` carrying the actual server
    /// message instead of a generic `ProtocolError`.
    #[tokio::test]
    async fn test_sp_prepare_surfaces_server_error_on_invalid_sql() {
        // References an undeclared parameter; the server rejects this during
        // prepare with msg 137 ("Must declare the scalar variable...").
        let invalid_sql = "select * from sys.databases where database_id = @missing";

        let mut connection = begin_connection(&build_tcp_datasource()).await;

        let res = connection
            .execute_sp_prepare_for_test(invalid_sql.to_string(), vec![], ())
            .await;

        match res {
            Ok(statement) => panic!("Expected sp_prepare to fail; got {statement:?}"),
            Err(Error::SqlServerError { diagnostics }) => {
                assert!(
                    diagnostics
                        .errors
                        .iter()
                        .any(|e| e.number != 0 && !e.message.is_empty()),
                    "expected at least one populated server error, got: {:?}",
                    diagnostics.errors,
                );
            }
            Err(other) => panic!(
                "Expected SqlServerError carrying the server diagnostic, got: {}",
                other
            ),
        }
    }

    /// End-to-end coverage for `sp_prepare` + `sp_execute` across a mix of
    /// parameter types. Creates a session-scoped temp table, populates a
    /// single row whose values are sent through `sp_executesql` (so the wire
    /// encoding round-trips), then for each column runs a
    /// `sp_prepare` -> `sp_execute` -> `sp_unprepare` cycle that filters by
    /// that column with a parameter of the matching `SqlType`. Each cycle
    /// asserts the row's id is returned, proving both the prepare-side
    /// `@params` declaration and the execute-side parameter encoding work
    /// for that type.
    ///
    /// Types deliberately not covered here:
    /// - `Char(_, N)` and `NChar(_, N)`: the parameter-declaration string
    ///   currently drops the length suffix; tracked separately as the
    ///   parameter-declaration alignment work.
    #[tokio::test]
    async fn test_sp_prepare_then_execute_against_temp_table() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;

        let create_sql = "create table #prepare_param_tests (
            id        int             not null,
            nvc       nvarchar(50)    null,
            nvm       nvarchar(max)   null,
            amt       decimal(18, 4)  null,
            dt2       datetime2(7)    null,
            t         time(7)         null,
            uid       uniqueidentifier null,
            raw       varbinary(16)   null,
            rawmax    varbinary(max)  null,
            big       bigint          null,
            sml       smallint        null,
            tny       tinyint         null,
            flag      bit             null,
            flt       float           null
        )";
        execute_non_query(&mut connection, create_sql.to_string())
            .await
            .unwrap();

        let nvc_val = SqlString::from_utf8_string("alpha".to_string());
        let nvm_val = SqlString::from_utf8_string(
            "long unicode value that exceeds typical inline length thresholds".to_string(),
        );
        let amt_val = DecimalParts::from_string("12345.6789", 18, 4).unwrap();
        let dt2_val = SqlDateTime2 {
            days: 737_438,
            time: SqlTime {
                time_nanoseconds: 372_300_000_000,
                scale: 7,
            },
        };
        let t_val = SqlTime {
            time_nanoseconds: 432_000_000_000,
            scale: 7,
        };
        let uid_val = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
        let raw_val: Vec<u8> = vec![0x00, 0x01, 0xFE, 0xFF];
        let rawmax_val: Vec<u8> = vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        let big_val: i64 = 9_876_543_210;
        let sml_val: i16 = -1234;
        let tny_val: u8 = 200;
        let flag_val: bool = true;
        let flt_val: f64 = 12_345.678_901_234_567;

        let make_param = |name: &str, value: SqlType| -> RpcParameter {
            RpcParameter::new(Some(name.into()), StatusFlags::NONE, value)
        };

        let insert_sql = "insert into #prepare_param_tests
            (id, nvc, nvm, amt, dt2, t, uid, raw, rawmax, big, sml, tny, flag, flt)
            values
            (1, @nvc, @nvm, @amt, @dt2, @t, @uid, @raw, @rawmax, @big, @sml, @tny, @flag, @flt)";

        let insert_params = vec![
            make_param("@nvc", SqlType::NVarchar(Some(nvc_val.clone()), 50)),
            make_param("@nvm", SqlType::NVarcharMax(Some(nvm_val.clone()))),
            make_param("@amt", SqlType::Decimal(Some(amt_val))),
            make_param("@dt2", SqlType::DateTime2(Some(dt2_val.clone()))),
            make_param("@t", SqlType::Time(Some(t_val.clone()))),
            make_param("@uid", SqlType::Uuid(Some(uid_val))),
            make_param("@raw", SqlType::VarBinary(Some(raw_val.clone()), 16)),
            make_param("@rawmax", SqlType::VarBinaryMax(Some(rawmax_val.clone()))),
            make_param("@big", SqlType::BigInt(Some(big_val))),
            make_param("@sml", SqlType::SmallInt(Some(sml_val))),
            make_param("@tny", SqlType::TinyInt(Some(tny_val))),
            make_param("@flag", SqlType::Bit(Some(flag_val))),
            make_param("@flt", SqlType::Float(Some(flt_val))),
        ];

        connection
            .execute_sp_executesql(insert_sql.to_string(), insert_params, ())
            .await
            .expect("seed row insert via sp_executesql");
        // Statement-wise execute leaves the batch positioned on the INSERT's
        // row count; drain it so the connection is idle for the prepare cycle.
        connection
            .advance_to_rows()
            .await
            .expect("drain seed insert");

        let cases: Vec<(&str, &str, SqlType)> = vec![
            ("nvc", "@nvc", SqlType::NVarchar(Some(nvc_val.clone()), 50)),
            ("nvm", "@nvm", SqlType::NVarcharMax(Some(nvm_val.clone()))),
            ("amt", "@amt", SqlType::Decimal(Some(amt_val))),
            ("dt2", "@dt2", SqlType::DateTime2(Some(dt2_val.clone()))),
            ("t", "@t", SqlType::Time(Some(t_val.clone()))),
            ("uid", "@uid", SqlType::Uuid(Some(uid_val))),
            ("raw", "@raw", SqlType::VarBinary(Some(raw_val.clone()), 16)),
            (
                "rawmax",
                "@rawmax",
                SqlType::VarBinaryMax(Some(rawmax_val.clone())),
            ),
            ("big", "@big", SqlType::BigInt(Some(big_val))),
            ("sml", "@sml", SqlType::SmallInt(Some(sml_val))),
            ("tny", "@tny", SqlType::TinyInt(Some(tny_val))),
            ("flag", "@flag", SqlType::Bit(Some(flag_val))),
            ("flt", "@flt", SqlType::Float(Some(flt_val))),
        ];

        for (column, param_name, value) in cases {
            let id = prepare_select_and_fetch_id(&mut connection, column, param_name, value).await;
            assert_eq!(
                id, 1,
                "filter on column `{column}` via sp_prepare/sp_execute should have returned id=1"
            );
        }
    }

    /// Runs the full prepare/execute/unprepare cycle for a single
    /// `WHERE <column> = <param>` filter against `#prepare_param_tests`
    /// and returns the scalar id from the matched row.
    async fn prepare_select_and_fetch_id(
        connection: &mut TdsClient,
        column: &str,
        param_name: &str,
        value: SqlType,
    ) -> i32 {
        let sql = format!(
            "select id from #prepare_param_tests where {column} = {param_name}",
            column = column,
            param_name = param_name,
        );
        let param = RpcParameter::new(Some(param_name.into()), StatusFlags::NONE, value);

        let statement = connection
            .execute_sp_prepare_for_test(sql.clone(), vec![param.clone()], ())
            .await
            .unwrap_or_else(|err| {
                panic!("sp_prepare failed for column `{column}`: {err}");
            });
        assert!(
            connection
                .prepared_handle_for_test(statement)
                .is_some_and(|handle| handle > 0),
            "expected positive prepared handle for column `{column}`"
        );

        connection
            .execute_sp_execute_for_test(statement, None, Some(vec![param]), ())
            .await
            .unwrap_or_else(|err| {
                panic!("sp_execute failed for column `{column}`: {err}");
            });

        let scalar = get_scalar_value(connection)
            .await
            .unwrap_or_else(|err| panic!("reading scalar for column `{column}` failed: {err}"));

        let id = match scalar {
            Some(ColumnValues::Int(value)) => value,
            other => panic!("expected Int scalar for column `{column}`, got {:?}", other),
        };

        connection
            .execute_sp_unprepare_for_test(statement, ())
            .await
            .unwrap_or_else(|err| {
                panic!("sp_unprepare failed for column `{column}`: {err}");
            });

        id
    }

    #[tokio::test]
    async fn test_sp_prepareexec_and_unprepare_multi_param() {
        let query = "select name from sys.databases where database_id = @database_id and compatibility_level > @compat_level";
        let database_id_param = RpcParameter::new(
            Some("@database_id".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        );

        let compat_level_param = RpcParameter::new(
            Some("@compat_level".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(100)),
        );

        let mut connection = begin_connection(&build_tcp_datasource()).await;

        let named_parameters = vec![database_id_param, compat_level_param];

        let mut orphan = None;
        let (statement_id, _) = connection
            .execute_sp_prepexec_for_test(
                query.to_string(),
                named_parameters.clone(),
                &mut orphan,
                (),
            )
            .await
            .unwrap();

        // Read the result set
        if connection.on_rows() {
            while connection.next_row().await.unwrap().is_some() {}
        }

        // Move to next result set to consume remaining tokens (including the
        // `@handle` return value).
        connection.advance_to_rows().await.unwrap();

        // The `@handle` RETURNVALUE is captured during the drain and recorded
        // under the statement's identity.
        let retrieved_handle = connection
            .prepared_handle_for_test(statement_id)
            .expect("sp_prepexec should surface the @handle during drain");
        assert!(retrieved_handle > 0);

        // Execute the prepared statement again
        connection
            .execute_sp_execute_for_test(statement_id, None, Some(named_parameters), ())
            .await
            .unwrap();

        let scalar_value = get_scalar_value(&mut connection).await.unwrap();
        if let Some(ColumnValues::String(value)) = scalar_value {
            assert_eq!(value.to_utf8_string(), "master".to_string());
        } else {
            unreachable!("Expected a string value");
        }

        let result = connection
            .execute_sp_unprepare_for_test(statement_id, ())
            .await;
        assert!(result.is_ok());
    }

    // Prepares and executes `sql` via sp_prepexec, drains the result set, and
    // returns the statement's identity plus the server-assigned handle.
    // `orphan` piggybacks a release of a prior statement onto the prepare (its
    // handle is sent as the `@handle` input).
    async fn prepexec_and_get_handle(
        connection: &mut mssql_tds::connection::tds_client::TdsClient,
        sql: &str,
        mut orphan: Option<StatementId>,
    ) -> (StatementId, i32) {
        let (statement_id, _) = connection
            .execute_sp_prepexec_for_test(sql.to_string(), vec![], &mut orphan, ())
            .await
            .unwrap();

        if connection.on_rows() {
            while connection.next_row().await.unwrap().is_some() {}
        }
        connection.advance_to_rows().await.unwrap();

        // The `@handle` RETURNVALUE arrives after the result set and is recorded
        // under `statement_id` during the drain.
        let handle = connection
            .prepared_handle_for_test(statement_id)
            .expect("sp_prepexec should surface the @handle during drain");
        (statement_id, handle)
    }

    // The sp_prepexec `@handle` piggyback: passing a prior prepared handle as
    // the `@handle` input makes the server drop that plan and re-prepare in the
    // same round trip, replacing a separate sp_unprepare. This validates that
    // the server accepts the input handle (i.e. treats `@handle` as in/out, not
    // pure output) and that the returned handle runs the new statement.
    // (Whether the freed plan number is reused is server-internal, so the test
    // does not assume `h1 != h2`.)
    #[tokio::test]
    async fn test_sp_prepexec_piggyback_reprepares_with_prior_handle() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;

        // First prepare+execute → handle h1.
        let (sid1, h1) = prepexec_and_get_handle(&mut connection, "SELECT 1 AS v", None).await;
        assert!(h1 > 0);

        // Re-prepare with new text, passing sid1 so its handle goes out as the
        // `@handle` input and the server drops h1's plan and prepares
        // "SELECT 2" in one RPC.
        let (sid2, h2) =
            prepexec_and_get_handle(&mut connection, "SELECT 2 AS v", Some(sid1)).await;
        assert!(h2 > 0);

        // The piggybacked drop released sid1's entry.
        assert_eq!(
            connection.prepared_handle_for_test(sid1),
            None,
            "the piggybacked drop should have evicted the orphan's handle"
        );

        // The returned handle runs the NEW statement.
        connection
            .execute_sp_execute_for_test(sid2, None, None, ())
            .await
            .unwrap();
        let scalar = get_scalar_value(&mut connection).await.unwrap();
        assert!(
            matches!(scalar, Some(ColumnValues::Int(2))),
            "re-prepared handle should run SELECT 2, got {scalar:?}"
        );

        connection
            .execute_sp_unprepare_for_test(sid2, ())
            .await
            .unwrap();
    }

    /// A procedure statement prepares through `sp_prepexecrpc` and re-executes
    /// its handle through `sp_execute`. Each execute reports the procedure's own
    /// RETURN value and returns its output by position, named after the
    /// argument it was sent as; an output in the first position must not be
    /// mistaken for the prepare's `@handle`.
    #[tokio::test]
    async fn test_prepared_procedure_reuses_its_rpc_handle() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;
        execute_non_query(
            &mut connection,
            "CREATE PROCEDURE #prepared_rpc @out INT OUTPUT, @in INT AS \
             BEGIN SELECT @in + 1 AS v; SET @out = @in * 2; RETURN 7; END"
                .to_string(),
        )
        .await
        .unwrap();

        let mut statement =
            PreparedStatement::procedure("#prepared_rpc", " EXEC #prepared_rpc @P1 OUTPUT,@P2  ");
        let mut orphaned = None;
        let mut handle = None;
        for value in [5, 6, 7] {
            let arguments = vec![
                RpcParameter::new(
                    Some("@P1".into()),
                    StatusFlags::BY_REF_VALUE,
                    SqlType::Int(None),
                ),
                RpcParameter::new(
                    Some("@P2".into()),
                    StatusFlags::NONE,
                    SqlType::Int(Some(value)),
                ),
            ];
            let result = connection
                .execute_prepared(&mut statement, arguments, &mut orphaned, ())
                .await
                .unwrap();
            assert!(matches!(result, StatementResult::Rows));
            assert!(matches!(
                connection.next_row().await.unwrap().as_deref(),
                Some([ColumnValues::Int(v)]) if *v == value + 1
            ));
            while connection.advance_to_rows().await.unwrap() {}

            assert_eq!(connection.get_return_status(), Some(7), "value {value}");
            let outputs = connection.get_return_values();
            assert_eq!(outputs.len(), 1, "value {value}");
            assert_eq!(outputs[0].param_name, "@P1");
            assert_eq!(outputs[0].value, ColumnValues::Int(value * 2));

            let id = statement.id().expect("materialized");
            let current = connection.prepared_handle_for_test(id);
            assert!(current.is_some());
            assert!(
                handle.is_none() || handle == current,
                "re-executes reuse the handle"
            );
            handle = current;
        }

        connection
            .unprepare(statement.id().unwrap(), ())
            .await
            .unwrap();
    }

    // Executes the query and reads till the end of the result.
    async fn execute_non_query(
        connection: &mut mssql_tds::connection::tds_client::TdsClient,
        query: String,
    ) -> TdsResult<()> {
        connection.execute(query, ()).await?;

        // Drain all result sets
        loop {
            if connection.on_rows() {
                while connection.next_row().await?.is_some() {}
            }
            if !connection.advance_to_rows().await? {
                break;
            }
        }

        Ok(())
    }

    fn sql_error_numbers(error: Error) -> Vec<u32> {
        match error {
            Error::SqlServerError { diagnostics } => {
                diagnostics.errors.iter().map(|e| e.number).collect()
            }
            other => panic!("expected a SQL Server error, got {other:?}"),
        }
    }

    /// Checks the connection answers its next request with that request's own
    /// result, not a token the previous response left unread.
    async fn assert_reusable(connection: &mut TdsClient) {
        assert!(!connection.is_connection_dead());
        connection
            .execute("SELECT 2".to_string(), ())
            .await
            .unwrap();
        let scalar = get_scalar_value(connection).await.unwrap();
        assert!(matches!(scalar, Some(ColumnValues::Int(2))), "{scalar:?}");
    }

    fn int_param(value: i32) -> RpcParameter {
        RpcParameter::new(
            Some("@P1".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(value)),
        )
    }

    /// A procedure called as an RPC raises, then returns a row set: the drain
    /// after the error reads the row set and the RPC's DONEPROC (#1220).
    #[tokio::test]
    async fn test_procedure_error_then_rowset_leaves_connection_reusable() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;
        execute_non_query(
            &mut connection,
            "CREATE PROCEDURE #RaiseThenSelect AS BEGIN RAISERROR('raised', 16, 1); SELECT 7 AS a; END"
                .to_string(),
        )
        .await
        .unwrap();

        let error = connection
            .execute_stored_procedure("#RaiseThenSelect".to_string(), None, None, ())
            .await
            .unwrap_err();

        assert_eq!(sql_error_numbers(error), [50000]);
        assert_reusable(&mut connection).await;
    }

    /// `sp_prepexec` returns its `@handle` after a failed statement's
    /// DONEINPROC, whether the error comes before or inside a row set. The
    /// handle must be captured and run on re-execution (#1220).
    #[tokio::test]
    async fn test_failed_prepexec_captures_handle_for_reuse() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;
        for (sql, failing) in [
            (
                "IF @P1 = 0 RAISERROR('raised', 16, 1) ELSE SELECT @P1 AS a",
                50000,
            ),
            ("SELECT 10 / @P1 AS a", 8134),
        ] {
            let mut statement = PreparedStatement::new(sql);
            let mut orphaned = None;

            let error = match connection
                .execute_prepared(&mut statement, vec![int_param(0)], &mut orphaned, ())
                .await
            {
                Err(error) => error,
                Ok(_) => connection.next_row().await.unwrap_err(),
            };
            assert_eq!(sql_error_numbers(error), [failing], "{sql}");
            let id = statement.id().expect("the failed prepexec's handle");
            assert_reusable(&mut connection).await;

            let result = connection
                .execute_prepared(&mut statement, vec![int_param(5)], &mut orphaned, ())
                .await
                .unwrap();
            assert!(matches!(result, StatementResult::Rows), "{sql}");
            assert_eq!(statement.id(), Some(id), "{sql}: re-prepared");
            let expected = if failing == 8134 { 2 } else { 5 };
            assert!(matches!(
                connection.next_row().await.unwrap().as_deref(),
                Some([ColumnValues::Int(value)]) if *value == expected
            ));
            connection.close_query().await.unwrap();
            connection.unprepare(id, ()).await.unwrap();
            assert_reusable(&mut connection).await;
        }
    }

    /// A parameter-array batch whose middle set fails reports the error on
    /// that set and reads every RPC's DONEPROC (#1220).
    #[tokio::test]
    async fn test_parameter_array_with_failing_set_leaves_connection_reusable() {
        let mut connection = begin_connection(&build_tcp_datasource()).await;
        let mut statement = PreparedStatement::new("SELECT 10 / @P1 AS a");
        let mut orphaned = None;
        let rows = [1, 0, 2]
            .into_iter()
            .enumerate()
            .map(|(index, value)| Ok((index, vec![int_param(value)])));

        let result = connection
            .execute_prepared_batch(&mut statement, rows, &mut orphaned, ())
            .await
            .unwrap();

        assert!(result.complete);
        let sets: Vec<_> = result
            .rows
            .iter()
            .map(|row| {
                let errors: Vec<_> = row.errors.iter().map(|e| e.number).collect();
                (row.row_index, row.has_result_set, errors)
            })
            .collect();
        assert_eq!(
            sets,
            [(0, true, vec![]), (1, true, vec![8134]), (2, true, vec![])]
        );
        assert_reusable(&mut connection).await;
        connection
            .unprepare(statement.id().unwrap(), ())
            .await
            .unwrap();
    }
}
