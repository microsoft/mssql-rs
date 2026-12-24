// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(test)]
mod common;

mod rpc_datatypes {
    use std::str::FromStr;

    use crate::common::{
        begin_connection, build_tcp_datasource, create_client, get_first_row, init_tracing,
    };
    use mssql_tds::connection::tds_client::TdsClient;
    use mssql_tds::core::TdsResult;
    use mssql_tds::datatypes::column_values::{
        SqlDate, SqlDateTime, SqlDateTime2, SqlDateTimeOffset, SqlMoney, SqlSmallDateTime,
        SqlSmallMoney, SqlTime,
    };
    use mssql_tds::datatypes::decoder::DecimalParts;
    use mssql_tds::datatypes::sql_string::SqlString;
    use mssql_tds::datatypes::sql_vector::SqlVector;
    use mssql_tds::datatypes::sqldatatypes::VectorBaseType;
    use mssql_tds::{
        datatypes::{column_values::ColumnValues, sqltypes::SqlType},
        message::parameters::rpc_parameters::{RpcParameter, StatusFlags},
    };
    use uuid::Uuid;

    #[ctor::ctor]
    fn init() {
        init_tracing();
    }

    #[tokio::test]
    async fn test_sp_execute_multi_data_types() {
        let int_value = 1;
        let tinyint_value = 2;
        let nvarchar_value = SqlString::from_utf8_string("Name".to_string());
        let bigint_value = 30;
        let bit_value = true;
        let varbinary_value = vec![1, 2, 3, 4];
        let binary_value = vec![1, 2, 3, 4];
        let float_value = 10.14;
        let real_value = 3.144567;
        let xml_value = "<root>Test</root>".to_string();
        let days = 200;

        let dayssincebeginning = 300;
        let timesincebeginning = 1000;

        let guid = "123e4567-e89b-12d3-a456-426614174000".to_string();

        let decimal = DecimalParts::new(true, 38, 38, 4294967173);

        let columns = vec![
            ("int", SqlType::Int(Some(int_value))),
            ("tinyint", SqlType::TinyInt(Some(tinyint_value))),
            (
                "nvarchar",
                SqlType::NVarchar(Some(nvarchar_value.clone()), 100),
            ),
            ("bigint", SqlType::BigInt(Some(bigint_value))),
            ("bit", SqlType::Bit(Some(bit_value))),
            (
                "varbinary",
                SqlType::VarBinary(Some(varbinary_value.clone()), 100),
            ),
            (
                "varbinarymax",
                SqlType::VarBinaryMax(Some(varbinary_value.clone())),
            ),
            (
                "binary",
                SqlType::Binary(Some(binary_value.clone()), binary_value.len() as u16),
            ),
            (
                "binary8000",
                SqlType::Binary(Some(binary_value.clone()), binary_value.len() as u16),
            ),
            ("float", SqlType::Float(Some(float_value))),
            ("real", SqlType::Real(Some(real_value))),
            ("xml", SqlType::Xml(Some(xml_value.clone().into()))),
            (
                "varchar",
                SqlType::NVarchar(Some(nvarchar_value.clone()), 200),
            ),
            ("date", SqlType::Date(Some(SqlDate::create(200).unwrap()))),
            (
                "datetime",
                SqlType::DateTime(Some(SqlDateTime {
                    days: dayssincebeginning,
                    time: timesincebeginning,
                })),
            ),
            (
                "datetime2",
                SqlType::DateTime2(Some(SqlDateTime2 {
                    days: dayssincebeginning as u32,
                    time: SqlTime {
                        time_nanoseconds: timesincebeginning as u64,
                        scale: 6,
                    },
                })),
            ),
            ("guid", SqlType::Uuid(Some(Uuid::from_str(&guid).unwrap()))),
            ("decimal", SqlType::Decimal(Some(decimal))),
            ("numeric", SqlType::Numeric(Some(decimal))),
            (
                "smallmoney",
                SqlType::SmallMoney(Some(SqlSmallMoney { int_val: 12345 })),
            ),
            (
                "money",
                SqlType::Money(Some(SqlMoney {
                    lsb_part: 1234,
                    msb_part: 5678,
                })),
            ),
        ];

        let query = generate_select_statement(&columns);

        let col_count = columns.len();
        let mut named_parameters = Vec::new();
        for column in columns.into_iter() {
            let param = RpcParameter::new(
                Some(format!("@{}", column.0).into()),
                StatusFlags::NONE,
                column.1,
            );
            named_parameters.push(param);
        }

        let mut connection = begin_connection(&build_tcp_datasource()).await;

        connection
            .execute_sp_executesql(query.to_string(), named_parameters, ())
            .await
            .unwrap();

        let (metadata, first_row_columns) = get_first_row(&mut connection).await.unwrap();

        for (i, column) in metadata.iter().enumerate() {
            println!("Column {i}: {column:?}");
        }

        assert_eq!(first_row_columns.len(), col_count);
        for (i, column) in first_row_columns.iter().enumerate() {
            match &column {
                ColumnValues::Int(value) => {
                    assert_eq!(*value, int_value);
                }
                ColumnValues::TinyInt(value) => {
                    assert_eq!(*value, tinyint_value);
                }
                ColumnValues::String(value) => {
                    assert_eq!(value, &SqlString::from_utf8_string("Name".to_string()));
                }
                ColumnValues::BigInt(value) => {
                    assert_eq!(*value, bigint_value);
                }
                ColumnValues::Bit(value) => {
                    assert_eq!(*value, bit_value);
                }
                ColumnValues::Bytes(value) => {
                    let col_name = metadata[i].column_name.clone();
                    assert_eq!(
                        value,
                        &vec![1, 2, 3, 4],
                        "Binary value mismatch for column {i} {column:?} {col_name}"
                    );
                }
                ColumnValues::Float(value) => {
                    assert_eq!(*value, float_value);
                }
                ColumnValues::Real(value) => {
                    assert_eq!(*value, real_value);
                }
                ColumnValues::Xml(value) => {
                    assert_eq!(*value, xml_value.clone().into());
                }
                ColumnValues::Date(value) => {
                    assert_eq!(value.get_days(), days);
                }
                ColumnValues::DateTime(value) => {
                    assert_eq!(value.days, dayssincebeginning);
                    assert_eq!(value.time, timesincebeginning);
                }
                ColumnValues::DateTime2(value) => {
                    assert_eq!(value.days, dayssincebeginning as u32);
                    assert_eq!(value.time.scale, 6);
                    assert_eq!(value.time.time_nanoseconds, timesincebeginning as u64);
                }
                ColumnValues::Uuid(value) => {
                    assert_eq!(value.to_string(), guid);
                }
                ColumnValues::Decimal(value) => {
                    assert_eq!(value, &decimal);
                }
                ColumnValues::Numeric(value) => {
                    assert_eq!(value, &decimal);
                }
                ColumnValues::SmallMoney(value) => {
                    assert_eq!(value.int_val, 12345);
                }
                ColumnValues::Money(value) => {
                    assert_eq!(value.lsb_part, 1234);
                    assert_eq!(value.msb_part, 5678);
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn test_sp_execute_null_for_data_types() {
        let columns = vec![
            ("nvarchar", SqlType::NVarchar(None, 100)),
            ("nvarcharmax", SqlType::NVarcharMax(None)),
            ("varbinary", SqlType::VarBinary(None, 100)),
            ("varbinarymax", SqlType::VarBinaryMax(None)),
            ("int", SqlType::Int(None)),
            ("tinyint", SqlType::TinyInt(None)),
            ("bigint", SqlType::BigInt(None)),
            ("bit", SqlType::Bit(None)),
            ("float", SqlType::Float(None)),
            ("real", SqlType::Real(None)),
            ("xml", SqlType::Xml(None)),
            ("varchar", SqlType::Varchar(None, 100)),
            ("varcharmax", SqlType::VarcharMax(None)),
            ("date", SqlType::Date(None)),
            ("datetime", SqlType::DateTime(None)),
            ("datetime2", SqlType::DateTime2(None)),
            ("guid", SqlType::Uuid(None)),
            ("decimal", SqlType::Decimal(None)),
            ("numeric", SqlType::Numeric(None)),
            ("smallmoney", SqlType::SmallMoney(None)),
            ("binary8000", SqlType::Binary(None, 8000)),
            ("money", SqlType::Money(None)),
        ];

        let query = generate_select_statement(&columns);

        let col_count = columns.len();
        let mut named_parameters = Vec::new();
        for column in columns.into_iter() {
            let param = RpcParameter::new(
                Some(format!("@{}", column.0).into()),
                StatusFlags::NONE,
                column.1,
            );
            named_parameters.push(param);
        }

        let mut connection = begin_connection(&build_tcp_datasource()).await;

        connection
            .execute_sp_executesql(query.to_string(), named_parameters, ())
            .await
            .unwrap();

        let (_, first_row_columns) = get_first_row(&mut connection).await.unwrap();

        assert_eq!(first_row_columns.len(), col_count);
        for column in first_row_columns.iter() {
            match &column {
                ColumnValues::Null => {
                    // Expecting null values for all columns
                }
                _ => {
                    panic!("Expected null values, but got: {column:?}");
                }
            }
        }
    }

    // This test exists so that it can exclusively be skipped or run for SQL servers which support the
    // new capability.
    #[allow(clippy::single_match)]
    #[tokio::test]
    async fn test_sp_execute_new_data_types() {
        let json_value = "[\"abc\",\"ghi\",\"def\"]".to_string();
        let vector_value = SqlVector::try_from_f32(vec![1.0, 2.5, 3.2, -0.5]).unwrap();
        let columns = vec![
            ("json", SqlType::Json(Some(json_value.clone().into()))),
            (
                "vector",
                SqlType::Vector(Some(vector_value.clone()), 4, VectorBaseType::Float32),
            ),
        ];

        let col_count = columns.len();
        let query = generate_select_statement(&columns);
        println!("{query}");
        let mut named_parameters = Vec::new();
        for column in columns.into_iter() {
            let param = RpcParameter::new(
                Some(format!("@{}", column.0).into()),
                StatusFlags::NONE,
                column.1,
            );
            named_parameters.push(param);
        }

        let mut connection = begin_connection(&build_tcp_datasource()).await;

        connection
            .execute_sp_executesql(query.to_string(), named_parameters, ())
            .await
            .unwrap();

        let (_, first_row_columns) = get_first_row(&mut connection).await.unwrap();

        assert_eq!(first_row_columns.len(), col_count);
        for column in first_row_columns.iter() {
            match &column {
                ColumnValues::Json(value) => {
                    assert_eq!(*value, json_value.clone().into());
                }
                ColumnValues::Vector(value) => {
                    assert_eq!(value, &vector_value);
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn test_bad_sql_statement_with_trailing_comma() -> TdsResult<()> {
        let mut client = create_client(&build_tcp_datasource()).await?;

        let query = "SELECT @bit AS bit,;".to_string();

        let mut named_parameters = Vec::new();
        let param = RpcParameter::new(
            Some("@bit".into()),
            StatusFlags::NONE,
            SqlType::Bit(Some(false)),
        );
        named_parameters.push(param);
        let result = client
            .execute_sp_executesql(query, named_parameters, ())
            .await;

        assert!(
            result.is_err(),
            "Expected an error due to trailing comma in SQL statement"
        );
        Ok(())
    }

    pub fn generate_select_statement(columns: &Vec<(&str, SqlType)>) -> String {
        let mut select_statement = String::from("SELECT\n");

        for (i, column) in columns.iter().enumerate() {
            select_statement.push_str(&format!("    @{} AS {} ", column.0, column.0));
            if i < columns.len() - 1 {
                select_statement.push_str(",\n");
            }
        }
        select_statement
    }

    /// Test that verifies packet size negotiation works correctly with sp_executesql.
    ///
    /// This test reproduces a bug where `notify_session_setting_change` only updated
    /// `self.packet_size` but NOT `self.tds_read_buffer.max_packet_size`. Since
    /// `execute_sp_executesql` doesn't call `reset_reader()` before executing, the
    /// validation check would reject valid packets that exceeded the initial 4096-byte
    /// limit but were within the negotiated size (e.g., 8000 bytes).
    ///
    /// The test executes a parameterized query returning large data that requires
    /// packets at the negotiated size.
    #[tokio::test]
    async fn test_sp_executesql_with_negotiated_packet_size() -> TdsResult<()> {
        let mut client = create_client(&build_tcp_datasource()).await?;

        // Create a large string value that will require negotiated packet size
        let large_string = "X".repeat(6000);
        let large_string2 = "Y".repeat(6000);

        let query =
            "SELECT @large1 AS LargeColumn1, @large2 AS LargeColumn2, @small AS SmallColumn"
                .to_string();

        let named_parameters = vec![
            RpcParameter::new(
                Some("@large1".into()),
                StatusFlags::NONE,
                SqlType::NVarcharMax(Some(SqlString::from_utf8_string(large_string.clone()))),
            ),
            RpcParameter::new(
                Some("@large2".into()),
                StatusFlags::NONE,
                SqlType::NVarcharMax(Some(SqlString::from_utf8_string(large_string2.clone()))),
            ),
            RpcParameter::new(
                Some("@small".into()),
                StatusFlags::NONE,
                SqlType::Int(Some(42)),
            ),
        ];

        // This would fail with "TDS packet length 8000 exceeds negotiated max packet size 4096"
        // if the buffer's max_packet_size wasn't updated in notify_session_setting_change
        client
            .execute_sp_executesql(query, named_parameters, ())
            .await?;

        let (metadata, first_row) = get_first_row(&mut client).await?;

        assert_eq!(metadata.len(), 3, "Expected 3 columns");
        assert_eq!(first_row.len(), 3, "Expected 3 column values");

        // Verify LargeColumn1
        match &first_row[0] {
            ColumnValues::String(s) => {
                assert_eq!(s.to_utf8_string().len(), 6000, "Expected 6000 X characters");
            }
            _ => panic!("Expected String value for LargeColumn1"),
        }

        // Verify LargeColumn2
        match &first_row[1] {
            ColumnValues::String(s) => {
                assert_eq!(s.to_utf8_string().len(), 6000, "Expected 6000 Y characters");
            }
            _ => panic!("Expected String value for LargeColumn2"),
        }

        // Verify SmallColumn
        match &first_row[2] {
            ColumnValues::Int(v) => {
                assert_eq!(*v, 42, "Expected SmallColumn to be 42");
            }
            _ => panic!("Expected Int value for SmallColumn"),
        }

        Ok(())
    }

    // ---------------------------------------------------------------
    // Helper: execute sp_executesql with typed params, return first row
    // ---------------------------------------------------------------
    async fn roundtrip_params(
        client: &mut TdsClient,
        params: Vec<(&str, SqlType)>,
    ) -> TdsResult<Vec<ColumnValues>> {
        let mut select = String::from("SELECT ");
        for (i, (name, _)) in params.iter().enumerate() {
            if i > 0 {
                select.push_str(", ");
            }
            select.push_str(&format!("@{name} AS [{name}]"));
        }

        let rpc_params: Vec<RpcParameter> = params
            .into_iter()
            .map(|(name, val)| {
                RpcParameter::new(Some(format!("@{name}").into()), StatusFlags::NONE, val)
            })
            .collect();

        client.execute_sp_executesql(select, rpc_params, ()).await?;
        let (_meta, row) = get_first_row(client).await?;
        Ok(row)
    }

    #[tokio::test]
    async fn time_all_scales() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        for scale in 0u8..=7 {
            let params = vec![(
                "t",
                SqlType::Time(Some(SqlTime {
                    time_nanoseconds: 1_234_567_890,
                    scale,
                })),
            )];
            let row = roundtrip_params(&mut client, params).await.unwrap();
            match &row[0] {
                ColumnValues::Time(t) => assert_eq!(t.scale, scale, "scale {scale} mismatch"),
                other => panic!("Expected Time, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn datetime2_all_scales() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        for scale in 0u8..=7 {
            let params = vec![(
                "dt2",
                SqlType::DateTime2(Some(SqlDateTime2 {
                    days: 738_000,
                    time: SqlTime {
                        time_nanoseconds: 5_000_000_000,
                        scale,
                    },
                })),
            )];
            let row = roundtrip_params(&mut client, params).await.unwrap();
            match &row[0] {
                ColumnValues::DateTime2(dt2) => {
                    assert_eq!(dt2.time.scale, scale, "scale {scale} mismatch");
                    assert_eq!(dt2.days, 738_000);
                }
                other => panic!("Expected DateTime2, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn datetimeoffset_all_scales() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        for scale in 0u8..=7 {
            let params = vec![(
                "dto",
                SqlType::DateTimeOffset(Some(SqlDateTimeOffset {
                    datetime2: SqlDateTime2 {
                        days: 738_000,
                        time: SqlTime {
                            time_nanoseconds: 1_000_000_000,
                            scale,
                        },
                    },
                    offset: -300,
                })),
            )];
            let row = roundtrip_params(&mut client, params).await.unwrap();
            match &row[0] {
                ColumnValues::DateTimeOffset(dto) => {
                    assert_eq!(dto.datetime2.time.scale, scale, "scale {scale} mismatch");
                    assert_eq!(dto.offset, -300);
                }
                other => panic!("Expected DateTimeOffset, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn text_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let val = SqlString::from_utf8_string("Hello text world".to_string());
        let row = roundtrip_params(&mut client, vec![("t", SqlType::Text(Some(val)))])
            .await
            .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "Hello text world"),
            other => panic!("Expected String from TEXT, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ntext_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let val = SqlString::from_utf8_string("Hello ntext 日本語".to_string());
        let row = roundtrip_params(&mut client, vec![("t", SqlType::NText(Some(val)))])
            .await
            .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "Hello ntext 日本語"),
            other => panic!("Expected String from NTEXT, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn text_null_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let row = roundtrip_params(&mut client, vec![("t", SqlType::Text(None))])
            .await
            .unwrap();
        assert_eq!(row[0], ColumnValues::Null);
    }

    #[tokio::test]
    async fn ntext_null_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let row = roundtrip_params(&mut client, vec![("t", SqlType::NText(None))])
            .await
            .unwrap();
        assert_eq!(row[0], ColumnValues::Null);
    }

    #[tokio::test]
    async fn image_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        for bytes in [Some(vec![0, 0xff, 7]), Some(vec![]), None] {
            let row = roundtrip_params(
                &mut client,
                vec![
                    ("image", SqlType::Image(bytes.clone())),
                    ("tail", SqlType::Int(Some(7))),
                ],
            )
            .await
            .unwrap();
            assert_eq!(
                row[0],
                bytes.map_or(ColumnValues::Null, ColumnValues::Bytes)
            );
            assert_eq!(row[1], ColumnValues::Int(7));
        }
    }

    #[tokio::test]
    async fn empty_legacy_text_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        for value in [
            SqlType::Text(Some(SqlString::from_utf8_string(String::new()))),
            SqlType::NText(Some(SqlString::from_utf8_string(String::new()))),
        ] {
            let row = roundtrip_params(
                &mut client,
                vec![("lob", value), ("tail", SqlType::Int(Some(7)))],
            )
            .await
            .unwrap();
            match &row[0] {
                ColumnValues::String(value) => assert!(value.to_utf8_string().is_empty()),
                other => panic!("Expected an empty legacy string, got {other:?}"),
            }
            assert_eq!(row[1], ColumnValues::Int(7));
        }
    }

    #[tokio::test]
    async fn nvarcharmax_large_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let large = "A".repeat(10_000);
        let val = SqlString::from_utf8_string(large.clone());
        let row = roundtrip_params(&mut client, vec![("v", SqlType::NVarcharMax(Some(val)))])
            .await
            .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), large),
            other => panic!("Expected String, got {other:?}"),
        }
    }

    /// Regression test for microsoft/mssql-python#547 (RPC / sp_executesql path).
    ///
    /// An empty NVARCHAR(MAX) RPC parameter previously desynced the PLP
    /// stream because the serializer wrote a zero-length chunk header (which
    /// IS the PLP terminator per MS-TDS) plus an explicit terminator,
    /// causing the server to misparse the next column.
    #[tokio::test]
    async fn nvarcharmax_empty_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let val = SqlString::from_utf8_string(String::new());
        let row = roundtrip_params(&mut client, vec![("v", SqlType::NVarcharMax(Some(val)))])
            .await
            .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), ""),
            other => panic!("Expected String, got {other:?}"),
        }
    }

    /// Regression test for microsoft/mssql-python#547 (VARCHAR(MAX) variant).
    #[tokio::test]
    async fn varcharmax_empty_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let val = SqlString::from_utf8_string(String::new());
        let row = roundtrip_params(&mut client, vec![("v", SqlType::VarcharMax(Some(val)))])
            .await
            .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), ""),
            other => panic!("Expected String, got {other:?}"),
        }
    }

    /// Regression test for microsoft/mssql-python#547 (VARBINARY(MAX) variant).
    #[tokio::test]
    async fn varbinarymax_empty_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let row = roundtrip_params(
            &mut client,
            vec![("v", SqlType::VarBinaryMax(Some(Vec::new())))],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Bytes(b) => assert!(b.is_empty()),
            other => panic!("Expected Bytes, got {other:?}"),
        }
    }

    /// Regression test for microsoft/mssql-python#547: ensure an empty MAX
    /// parameter that precedes a subsequent parameter does not corrupt the
    /// stream alignment for the next value.
    #[tokio::test]
    async fn empty_nvarcharmax_followed_by_int_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let row = roundtrip_params(
            &mut client,
            vec![
                (
                    "s",
                    SqlType::NVarcharMax(Some(SqlString::from_utf8_string(String::new()))),
                ),
                ("i", SqlType::Int(Some(42))),
            ],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), ""),
            other => panic!("Expected String, got {other:?}"),
        }
        match &row[1] {
            ColumnValues::Int(i) => assert_eq!(*i, 42),
            other => panic!("Expected Int, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn varcharmax_large_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let large = "B".repeat(10_000);
        let val = SqlString::from_utf8_string(large.clone());
        let row = roundtrip_params(&mut client, vec![("v", SqlType::VarcharMax(Some(val)))])
            .await
            .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), large),
            other => panic!("Expected String, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn varbinarymax_large_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let data: Vec<u8> = (0..10_000).map(|i| (i % 256) as u8).collect();
        let row = roundtrip_params(
            &mut client,
            vec![("v", SqlType::VarBinaryMax(Some(data.clone())))],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Bytes(b) => assert_eq!(b, &data),
            other => panic!("Expected Bytes, got {other:?}"),
        }
    }

    #[tokio::test]
    #[ignore = "CHAR/NCHAR get_meta_type_name not yet implemented"]
    async fn char_nchar_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let char_val = SqlString::from_utf8_string("ABC".to_string());
        let nchar_val = SqlString::from_utf8_string("XYZ".to_string());
        let row = roundtrip_params(
            &mut client,
            vec![
                ("c", SqlType::Char(Some(char_val), 10)),
                ("n", SqlType::NChar(Some(nchar_val), 10)),
            ],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert!(s.to_utf8_string().starts_with("ABC")),
            other => panic!("Expected String from CHAR, got {other:?}"),
        }
        match &row[1] {
            ColumnValues::String(s) => assert!(s.to_utf8_string().starts_with("XYZ")),
            other => panic!("Expected String from NCHAR, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn varchar_overflow_to_plp() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let val = SqlString::from_utf8_string("test".to_string());
        let row = roundtrip_params(&mut client, vec![("v", SqlType::Varchar(Some(val), 9000))])
            .await
            .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "test"),
            other => panic!("Expected String, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn nvarchar_overflow_to_plp() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let val = SqlString::from_utf8_string("test".to_string());
        let row = roundtrip_params(&mut client, vec![("v", SqlType::NVarchar(Some(val), 5000))])
            .await
            .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "test"),
            other => panic!("Expected String, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn smalldatetime_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let row = roundtrip_params(
            &mut client,
            vec![(
                "sdt",
                SqlType::SmallDateTime(Some(SqlSmallDateTime {
                    days: 44000u16,
                    time: 720u16,
                })),
            )],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::SmallDateTime(sdt) => {
                assert_eq!(sdt.days, 44000u16);
                assert_eq!(sdt.time, 720u16);
            }
            other => panic!("Expected SmallDateTime, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn date_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let d = SqlDate::create(738_000).unwrap();
        let row = roundtrip_params(&mut client, vec![("d", SqlType::Date(Some(d)))])
            .await
            .unwrap();
        match &row[0] {
            ColumnValues::Date(d) => assert_eq!(d.get_days(), 738_000),
            other => panic!("Expected Date, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn money_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let row = roundtrip_params(
            &mut client,
            vec![
                (
                    "m",
                    SqlType::Money(Some(SqlMoney {
                        lsb_part: 100_000,
                        msb_part: 0,
                    })),
                ),
                (
                    "sm",
                    SqlType::SmallMoney(Some(SqlSmallMoney { int_val: 50_000 })),
                ),
            ],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Money(m) => assert_eq!(m.lsb_part, 100_000),
            other => panic!("Expected Money, got {other:?}"),
        }
        match &row[1] {
            ColumnValues::SmallMoney(sm) => assert_eq!(sm.int_val, 50_000),
            other => panic!("Expected SmallMoney, got {other:?}"),
        }
    }

    // ---------------------------------------------------------------
    // sql_variant RPC round-trips (server actually receives the type)
    //
    // A value sent as `SqlType::Variant(inner)` is declared `sql_variant`
    // on the wire. `SELECT @v` returns a sql_variant column, which the
    // decoder unwraps back to the inner base type's `ColumnValues`.
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn variant_int_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let row = roundtrip_params(
            &mut client,
            vec![("v", SqlType::Variant(Box::new(SqlType::Int(Some(42)))))],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Int(v) => assert_eq!(*v, 42),
            other => panic!("Expected Int from sql_variant, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn variant_bigint_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let row = roundtrip_params(
            &mut client,
            vec![(
                "v",
                SqlType::Variant(Box::new(SqlType::BigInt(Some(9_000_000_000)))),
            )],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::BigInt(v) => assert_eq!(*v, 9_000_000_000),
            other => panic!("Expected BigInt from sql_variant, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn variant_bit_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let row = roundtrip_params(
            &mut client,
            vec![("v", SqlType::Variant(Box::new(SqlType::Bit(Some(true)))))],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Bit(v) => assert!(*v),
            other => panic!("Expected Bit from sql_variant, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn variant_uuid_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let guid = "123e4567-e89b-12d3-a456-426614174000";
        let row = roundtrip_params(
            &mut client,
            vec![(
                "v",
                SqlType::Variant(Box::new(SqlType::Uuid(Some(Uuid::from_str(guid).unwrap())))),
            )],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Uuid(v) => assert_eq!(v.to_string(), guid),
            other => panic!("Expected Uuid from sql_variant, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn variant_nvarchar_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let val = SqlString::from_utf8_string("héllo 日本語".to_string());
        let row = roundtrip_params(
            &mut client,
            vec![(
                "v",
                SqlType::Variant(Box::new(SqlType::NVarchar(Some(val), 50))),
            )],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "héllo 日本語"),
            other => panic!("Expected String from sql_variant, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn variant_varbinary_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let data = vec![1u8, 2, 3, 4, 5];
        let row = roundtrip_params(
            &mut client,
            vec![(
                "v",
                SqlType::Variant(Box::new(SqlType::VarBinary(Some(data.clone()), 100))),
            )],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Bytes(b) => assert_eq!(b, &data),
            other => panic!("Expected Bytes from sql_variant, got {other:?}"),
        }
    }

    /// Regression coverage for PR review comment 96219: the inner Decimal/Numeric
    /// precision and scale must be preserved through the sql_variant wire path
    /// (they are sourced from the value, not forced to 38/0 by the context).
    #[tokio::test]
    async fn variant_decimal_preserves_precision_scale() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        // 123.45 -> precision 5, scale 2. If scale were forced to 0 the value
        // would come back as a whole number instead of "123.45".
        let dp = DecimalParts::from_string("123.45", 5, 2).unwrap();
        let row = roundtrip_params(
            &mut client,
            vec![("v", SqlType::Variant(Box::new(SqlType::Decimal(Some(dp)))))],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Decimal(d) | ColumnValues::Numeric(d) => {
                assert_eq!(format!("{d}"), "123.45");
                assert_eq!(d.scale, 2);
                assert_eq!(d.precision, 5);
            }
            other => panic!("Expected Decimal/Numeric from sql_variant, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn variant_high_precision_decimal_roundtrip() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let dp = DecimalParts::from_string("123456.789", 9, 3).unwrap();
        let row = roundtrip_params(
            &mut client,
            vec![("v", SqlType::Variant(Box::new(SqlType::Numeric(Some(dp)))))],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Decimal(d) | ColumnValues::Numeric(d) => {
                assert_eq!(format!("{d}"), "123456.789");
                assert_eq!(d.scale, 3);
            }
            other => panic!("Expected Numeric from sql_variant, got {other:?}"),
        }
    }

    /// Boundary case for PR review comment 96220: a sized string at the non-MAX
    /// limit (`nvarchar(4000)`) is accepted inside a sql_variant and round-trips.
    #[tokio::test]
    async fn variant_nvarchar_at_max_chars_accepted() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let val = SqlString::from_utf8_string("boundary".to_string());
        let row = roundtrip_params(
            &mut client,
            vec![(
                "v",
                SqlType::Variant(Box::new(SqlType::NVarchar(Some(val), 4000))),
            )],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::String(s) => assert_eq!(s.to_utf8_string(), "boundary"),
            other => panic!("Expected String from sql_variant, got {other:?}"),
        }
    }

    /// Boundary case for PR review comment 96220: a sized binary at the non-MAX
    /// limit (`varbinary(8000)`) is accepted inside a sql_variant and round-trips.
    #[tokio::test]
    async fn variant_varbinary_at_max_len_accepted() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let data = vec![7u8, 8, 9];
        let row = roundtrip_params(
            &mut client,
            vec![(
                "v",
                SqlType::Variant(Box::new(SqlType::VarBinary(Some(data.clone()), 8000))),
            )],
        )
        .await
        .unwrap();
        match &row[0] {
            ColumnValues::Bytes(b) => assert_eq!(b, &data),
            other => panic!("Expected Bytes from sql_variant, got {other:?}"),
        }
    }

    /// PR review comment 96220: a sized string whose declared length is promoted
    /// to MAX/PLP (`nvarchar(4001)`) cannot live in a sql_variant and is rejected
    /// by the full execute path before reaching the server.
    #[tokio::test]
    async fn variant_oversized_nvarchar_rejected() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let val = SqlString::from_utf8_string("x".to_string());
        let result = roundtrip_params(
            &mut client,
            vec![(
                "v",
                SqlType::Variant(Box::new(SqlType::NVarchar(Some(val), 4001))),
            )],
        )
        .await;
        assert!(
            matches!(result, Err(mssql_tds::error::Error::UsageError(_))),
            "expected UsageError for oversized nvarchar in sql_variant, got {result:?}"
        );
    }

    /// PR review comment 96220: an oversized declared binary length
    /// (`varbinary(8001)`) is promoted to MAX and rejected inside a sql_variant.
    #[tokio::test]
    async fn variant_oversized_varbinary_rejected() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let result = roundtrip_params(
            &mut client,
            vec![(
                "v",
                SqlType::Variant(Box::new(SqlType::VarBinary(Some(vec![1, 2]), 8001))),
            )],
        )
        .await;
        assert!(
            matches!(result, Err(mssql_tds::error::Error::UsageError(_))),
            "expected UsageError for oversized varbinary in sql_variant, got {result:?}"
        );
    }

    /// PR review comment 96221: wrapping a table-valued parameter in a sql_variant
    /// is rejected by the full execute path rather than silently sent as NULL.
    #[tokio::test]
    async fn variant_table_rejected() {
        let mut client = begin_connection(&build_tcp_datasource()).await;
        let tvp = SqlType::Table(
            mssql_tds::datatypes::sql_tvp::TvpTypeName::new(None, "MyType".to_string()),
            None,
        );
        let result =
            roundtrip_params(&mut client, vec![("v", SqlType::Variant(Box::new(tvp)))]).await;
        assert!(
            matches!(result, Err(mssql_tds::error::Error::UsageError(_))),
            "expected UsageError for TVP in sql_variant, got {result:?}"
        );
    }
}
