// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.


    /// SQL Server tags variable assignment as `SQLSELECT` and still sets
    /// `DONE_COUNT`, which is why a no-row `SQLSELECT` count is never an update
    /// count. The same tag on a row set's own DONE carries the real row count.
    #[test]
    fn a_row_set_count_is_reported_even_when_tagged_sqlselect() {
        let mut client = create_test_client();
        client
            .handle_row_done(
                DoneToken {
                    status: DoneStatus::COUNT,
                    cur_cmd: CurrentCommand::Select,
                    row_count: 2,
                },
                false,
            )
            .unwrap();
        assert_eq!(client.last_result_row_count(), Some(2));
    }

    /// Every statement's count comes from the statement walk itself: a row set's
    /// from `last_result_row_count` once its rows are read, a DML statement's
    /// from `NoRows`. A new row set starts with no count, so one row set's count
    /// is never read as the next one's.
    #[tokio::test]
    async fn every_statement_count_comes_from_the_statement_walk() {
        let mut client = create_test_client_with_tokens(vec![
            int_col_metadata(1),
            done_count(CurrentCommand::Select, 2, true),
            done_count(CurrentCommand::Update, 3, true),
            int_col_metadata(1),
            done_count(CurrentCommand::Select, 1, false),
        ]);

        assert_eq!(
            client.execute("q".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(client.last_result_row_count(), None);
        assert!(client.next_row().await.unwrap().is_none());
        assert_eq!(client.last_result_row_count(), Some(2));

        assert_eq!(
            client.advance().await.unwrap(),
            StatementResult::NoRows {
                rows_affected: Some(3)
            }
        );
        assert_eq!(
            client.last_result_row_count(),
            None,
            "a no-row statement must not report the previous row set's count"
        );

        assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
        assert_eq!(
            client.last_result_row_count(),
            None,
            "a new row set must not report the previous one's count"
        );
        assert!(client.next_row().await.unwrap().is_none());
        assert_eq!(client.last_result_row_count(), Some(1));
        assert_eq!(client.advance().await.unwrap(), StatementResult::End);

        // Ending the request clears it, including when the walk already ended.
        client.close_query().await.unwrap();
        assert_eq!(client.last_result_row_count(), None);
    }

    fn ranked_classification(rank: crate::token::data_classification::SensitivityRank) -> Tokens {
        use crate::token::data_classification::{
            DataClassificationMetadata, DataClassificationVersion,
        };
        Tokens::DataClassification(DataClassificationMetadata {
            version: DataClassificationVersion::Version2,
            sensitivity_labels: Vec::new(),
            information_types: Vec::new(),
            rank: Some(rank),
            columns: Vec::new(),
        })
    }

    fn classification_rank(
        client: &TdsClient,
    ) -> Option<crate::token::data_classification::SensitivityRank> {
        client
            .data_classification()
            .and_then(|metadata| metadata.rank)
    }

    #[test]
    fn classification_never_covers_more_columns_than_the_result_set() {
        use crate::token::data_classification::{
            ColumnSensitivity, DataClassificationMetadata, DataClassificationVersion,
        };
        let classification = |columns: usize| DataClassificationMetadata {
            version: DataClassificationVersion::Version1,
            sensitivity_labels: Vec::new(),
            information_types: Vec::new(),
            rank: None,
            columns: vec![
                ColumnSensitivity {
                    properties: Vec::new()
                };
                columns
            ],
        };
        let metadata = int_column_metadata(2);
        for (columns, kept) in [(0, true), (1, true), (2, true), (3, false)] {
            let result =
                TdsClient::check_classification_columns(classification(columns), &metadata);
            assert_eq!(result.is_some(), kept, "{columns} columns: {result:?}");
        }
    }

    /// DATACLASSIFICATION follows the COLMETADATA it classifies. One that does
    /// not (here between DONE and the next COLMETADATA) belongs to no result
    /// set, and neither it nor the first set's token may reach the second set.
    #[tokio::test]
    async fn classification_is_attached_to_the_result_set_it_follows() {
        use crate::token::data_classification::SensitivityRank;

        let mut client = create_test_client_with_tokens(vec![
            int_col_metadata(1),
            ranked_classification(SensitivityRank::High),
            done_count(CurrentCommand::Select, 0, true),
            ranked_classification(SensitivityRank::Low),
            int_col_metadata(1),
            done_count(CurrentCommand::Select, 0, true),
            int_col_metadata(1),
            ranked_classification(SensitivityRank::Critical),
            done_count(CurrentCommand::Select, 0, false),
        ]);

        assert_eq!(
            client.execute("q".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(classification_rank(&client), Some(SensitivityRank::High));
        assert!(client.next_row().await.unwrap().is_none());
        assert_eq!(classification_rank(&client), Some(SensitivityRank::High));

        assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
        assert_eq!(classification_rank(&client), None);

        assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
        assert_eq!(
            classification_rank(&client),
            Some(SensitivityRank::Critical)
        );
        assert!(client.next_row().await.unwrap().is_none());

        assert_eq!(client.advance().await.unwrap(), StatementResult::End);
        assert_eq!(classification_rank(&client), None);
        assert!(!client.is_connection_dead());
    }

    /// Classification is tied to the metadata allocation it was read with, so
    /// a path that replaces `current_metadata` without reading a new
    /// COLMETADATA cannot surface it.
    #[tokio::test]
    async fn classification_is_hidden_once_its_metadata_is_not_current() {
        use crate::token::data_classification::SensitivityRank;

        let mut client = create_test_client_with_tokens(vec![
            int_col_metadata(1),
            ranked_classification(SensitivityRank::High),
            done_count(CurrentCommand::Select, 0, false),
        ]);
        client.execute("q".to_string(), ()).await.unwrap();
        assert_eq!(classification_rank(&client), Some(SensitivityRank::High));

        client.current_metadata = Some(int_column_metadata(1));
        assert_eq!(classification_rank(&client), None);
        client.current_metadata = None;
        assert_eq!(classification_rank(&client), None);
    }

    /// Closing a classified result set before reading it drains the stream;
    /// the drain must pass over the DATACLASSIFICATION tokens too, and leave
    /// no classification behind.
    #[tokio::test]
    async fn close_query_drains_past_data_classification_tokens() {
        use crate::token::data_classification::SensitivityRank;

        let mut client = create_test_client_with_tokens(vec![
            int_col_metadata(1),
            ranked_classification(SensitivityRank::Low),
            done_count(CurrentCommand::Select, 0, true),
            int_col_metadata(1),
            ranked_classification(SensitivityRank::Medium),
            done_count(CurrentCommand::Select, 0, false),
        ]);

        assert_eq!(
            client.execute("q".to_string(), ()).await.unwrap(),
            StatementResult::Rows
        );
        assert_eq!(classification_rank(&client), Some(SensitivityRank::Low));
        client.close_query().await.unwrap();

        assert_eq!(classification_rank(&client), None);
        assert!(client.current_data_classification.is_none());
        assert!(!client.has_open_batch());
        assert!(!client.is_connection_dead());
    }

    /// The look-ahead reads from the wire, so its time comes out of the
    /// request budget like any other response read.
    #[tokio::test]
    async fn classification_look_ahead_is_charged_to_the_request_timeout() {
        use crate::token::data_classification::SensitivityRank;

        let delay = Duration::from_millis(50);
        let mut transport = TestTransport::with_tokens(vec![
            int_col_metadata(1),
            ranked_classification(SensitivityRank::High),
            done_count(CurrentCommand::Select, 0, true),
            int_col_metadata(1),
            done_count(CurrentCommand::Select, 0, false),
        ]);
        transport.classification_delay = Some(delay);
        let observed = Arc::clone(&transport.receive_timeouts);
        let mut client = create_test_client_with_transport(transport);

        client
            .execute("q".to_string(), ExecuteOptions::new().timeout_secs(10))
            .await
            .unwrap();
        assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);

        let observed = observed.lock().unwrap();
        let look_ahead = observed[1].expect("the look-ahead runs under the budget");
        let next_read = observed[2].expect("the next read runs under the budget");
        assert!(
            next_read <= look_ahead - delay,
            "look-ahead time was not charged: {look_ahead:?} then {next_read:?}"
        );
    }

    /// A timeout or cancellation during the look-ahead goes through the same
    /// ATTENTION settlement as any other read: the batch is closed, and a
    /// settled interruption leaves the connection usable.
    #[tokio::test]
    async fn interrupted_classification_look_ahead_settles_without_retiring() {
        for error in [
            crate::error::Error::OperationCancelledError("cancelled".to_string()),
            crate::error::Error::TimeoutError(crate::error::TimeoutErrorType::String(
                "timed out".to_string(),
            )),
        ] {
            let mut transport = TestTransport::with_tokens(vec![
                int_col_metadata(1),
                done_count(CurrentCommand::Select, 0, true),
                int_col_metadata(1),
                done_count(CurrentCommand::Select, 0, false),
            ]);
            transport.classification_error = Some((1, error));
            let mut client = create_test_client_with_transport(transport);

            client.execute("q".to_string(), ()).await.unwrap();
            assert!(client.has_open_batch());
            let error = client.advance().await.unwrap_err();
            assert!(
                matches!(
                    error,
                    crate::error::Error::OperationCancelledError(_)
                        | crate::error::Error::TimeoutError(_)
                ),
                "{error}"
            );
            assert!(!client.has_open_batch());
            assert!(!client.is_connection_dead());
            assert!(client.data_classification().is_none());
        }
    }

    /// Under `Abort`, `fail_read` retires nothing but a rejected token, and on
    /// the first result no batch is open yet for a later drain to fail on. A
    /// reader error during the look-ahead is retired there instead: a lost
    /// transport keeps recovery armed, a desynchronized stream disarms it.
    #[tokio::test]
    async fn a_reader_error_in_the_first_look_ahead_retires_the_connection() {
        for (error, recovery_stays_armed) in [
            (
                crate::error::Error::ConnectionClosed("lost".to_string()),
                true,
            ),
            (
                crate::error::Error::ProtocolError("bad packet header".to_string()),
                false,
            ),
        ] {
            let mut transport = TestTransport::with_tokens(vec![
                int_col_metadata(1),
                done_count(CurrentCommand::Select, 0, false),
            ]);
            transport.classification_error = Some((0, error));
            let mut client = create_test_client_with_transport(transport);
            client.recovery_context.session_recovery_negotiated = true;

            let error = client.execute("q".to_string(), ()).await.unwrap_err();
            assert!(!is_classification_error(&error), "{error}");
            assert!(client.is_connection_dead(), "{error}");
            assert_eq!(
                client.is_session_recovery_enabled(),
                recovery_stays_armed,
                "{error}"
            );
            assert!(client.data_classification().is_none());
        }
    }

    /// A batched prepared execution positions its result sets through its own
    /// reader, which must attach classification the same way.
    #[tokio::test]
    async fn prepared_batch_result_sets_carry_their_classification() {
        use crate::token::data_classification::SensitivityRank;

        let tokens = vec![
            empty_col_metadata(),
            ranked_classification(SensitivityRank::Medium),
            batch_done_in_proc(1),
            batch_done_proc(true, false),
            empty_col_metadata(),
            batch_done_in_proc(1),
            batch_done_proc(false, false),
        ];
        let (mut client, _) = create_capturing_client(tokens);
        let statement_id = client.register_prepared_handle_for_test(42);
        let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
        client
            .begin_execute_prepared_batch(
                &mut statement,
                vec![Ok((2, Vec::new())), Ok((5, Vec::new()))],
                &mut None,
                (),
            )
            .await
            .unwrap();
        assert!(client.on_rows());
        assert_eq!(classification_rank(&client), Some(SensitivityRank::Medium));

        assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
        assert_eq!(classification_rank(&client), None);
        assert_eq!(client.advance().await.unwrap(), StatementResult::End);
    }

    /// The prepared-batch drain reads rows itself rather than through
    /// `fail_read`, and its caller only closes the batch, so it needs the same
    /// rule for a token it could not read past.
    #[tokio::test]
    async fn an_unreadable_token_in_the_prepared_batch_drain_retires_the_connection() {
        use crate::token::tokens::{TokenType, no_parser_error};
        for error in [
            crate::token::parsers::data_classification_parser::classification_error(
                "token received but the feature was not negotiated",
            ),
            TokenType::try_from(0xA6).unwrap_err(),
            no_parser_error(&TokenType::AltMetadata),
        ] {
            let mut transport = TestTransport::with_tokens(vec![empty_col_metadata()]);
            transport.row_read_error = Some(error);
            let mut client = create_test_client_with_transport(transport);
            client.recovery_context.session_recovery_negotiated = true;
            let statement_id = client.register_prepared_handle_for_test(42);
            let mut statement =
                PreparedStatement::materialized_for_test("SELECT @P1", statement_id);

            let error = client
                .execute_prepared_batch(&mut statement, vec![Ok((0, Vec::new()))], &mut None, ())
                .await
                .unwrap_err();
            assert!(TdsClient::leaves_a_token_unread(&error), "{error}");
            assert!(client.is_connection_dead(), "{error}");
            assert!(!client.is_session_recovery_enabled(), "{error}");
            assert!(!client.has_open_batch(), "{error}");
        }
    }

    /// A drain discards classification without logging what it says: its
    /// labels and information types describe the data, so only the token is
    /// named. The capture is checked to have seen the drain.
    #[tokio::test]
    async fn draining_a_classification_logs_no_labels_or_information_types() {
        use crate::token::data_classification::{
            ColumnSensitivity, DataClassificationMetadata, DataClassificationVersion,
            InformationType, SensitivityLabel,
        };
        use tracing::instrument::WithSubscriber;

        let classification = Tokens::DataClassification(DataClassificationMetadata {
            version: DataClassificationVersion::Version1,
            sensitivity_labels: vec![SensitivityLabel {
                name: "LabelNameMarker".to_string(),
                id: "LabelIdMarker".to_string(),
            }],
            information_types: vec![InformationType {
                name: "TypeNameMarker".to_string(),
                id: "TypeIdMarker".to_string(),
            }],
            rank: None,
            columns: vec![ColumnSensitivity {
                properties: Vec::new(),
            }],
        });
        let (mut client, _) = create_capturing_client(vec![
            int_col_metadata(1),
            classification,
            batch_done_in_proc(1),
            batch_done_proc(false, false),
        ]);
        let statement_id = client.register_prepared_handle_for_test(42);
        let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", statement_id);

        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("off,mssql_tds=trace")
            .without_time()
            .with_ansi(false)
            .with_writer(logs.reopen().unwrap())
            .finish();
        client
            .execute_prepared_batch(&mut statement, vec![Ok((0, Vec::new()))], &mut None, ())
            .with_subscriber(subscriber)
            .await
            .unwrap();

        let logs = std::fs::read_to_string(logs.path()).unwrap();
        assert!(
            logs.contains("Skipping DATACLASSIFICATION while draining"),
            "{logs}"
        );
        for marker in [
            "LabelNameMarker",
            "LabelIdMarker",
            "TypeNameMarker",
            "TypeIdMarker",
        ] {
            assert!(!logs.contains(marker), "{marker} logged:\n{logs}");
        }
        assert!(!client.is_connection_dead());
    }

    /// Under `Continue` one error can be reflected by both the failing
    /// statement's DONEINPROC and the enclosing DONEPROC. Both are accepted, and
    /// the chain is closed afterwards.
    #[tokio::test]
    async fn a_returned_error_allows_error_on_done_in_proc_and_done_proc() {
        let mut client = create_test_client_with_tokens(vec![
            Tokens::Error(error_token_with_severity(16)),
            Tokens::DoneInProc(DoneToken {
                status: DoneStatus::ERROR | DoneStatus::MORE,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
            Tokens::DoneProc(DoneToken {
                status: DoneStatus::ERROR,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
        ]);
        client.batch_error_mode = BatchErrorMode::Continue;

        assert!(matches!(
            client.advance_to_result_boundary().await,
            Err(crate::error::Error::SqlServerError { .. })
        ));
        assert!(client.statement_error_completion_pending);
        assert!(client.has_open_batch());
        assert!(matches!(
            client.advance_to_result_boundary().await.unwrap(),
            ResultBoundaryKind::End
        ));
        assert!(!client.statement_error_completion_pending);
    }

    #[tokio::test]
    async fn a_returned_error_allows_error_only_on_done_proc() {
        let mut client = create_test_client_with_tokens(vec![
            Tokens::Error(error_token_with_severity(16)),
            Tokens::DoneInProc(DoneToken {
                status: DoneStatus::MORE,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
            Tokens::DoneProc(DoneToken {
                status: DoneStatus::ERROR,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
        ]);
        client.batch_error_mode = BatchErrorMode::Continue;

        assert!(matches!(
            client.advance_to_result_boundary().await,
            Err(crate::error::Error::SqlServerError { .. })
        ));
        assert!(client.statement_error_completion_pending);
        assert!(matches!(
            client.advance_to_result_boundary().await.unwrap(),
            ResultBoundaryKind::End
        ));
        assert!(!client.statement_error_completion_pending);
    }

    /// The allowance belongs to the error that was returned. It is spent by the
    /// DONE that closes that statement, so a later error-flagged DONE with no
    /// ERROR of its own is still reported as the protocol violation it is.
    #[tokio::test]
    async fn the_allowance_does_not_outlive_the_failed_statement() {
        let mut client = create_test_client_with_tokens(vec![
            Tokens::Error(error_token_with_severity(16)),
            Tokens::Done(DoneToken {
                status: DoneStatus::ERROR | DoneStatus::MORE,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
            Tokens::Done(DoneToken {
                status: DoneStatus::ERROR,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
        ]);
        client.batch_error_mode = BatchErrorMode::Continue;

        assert!(client.advance_to_result_boundary().await.is_err());
        assert!(matches!(
            client.advance_to_result_boundary().await,
            Err(crate::error::Error::ProtocolError(_))
        ));
    }

    /// The allowance also ends where the next result set begins: in a procedure
    /// doing `RAISERROR(...); SELECT 2`, the failed statement's error-flagged
    /// DONEINPROC precedes the COLMETADATA, so an error-flagged DONEINPROC
    /// closing the succeeding row set is unpaired.
    #[tokio::test]
    async fn the_allowance_does_not_span_the_next_row_set() {
        let mut client = create_test_client_with_tokens(vec![
            Tokens::Error(error_token_with_severity(16)),
            Tokens::DoneInProc(DoneToken {
                status: DoneStatus::ERROR | DoneStatus::MORE,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
            int_col_metadata(1),
            Tokens::DoneInProc(DoneToken {
                status: DoneStatus::ERROR | DoneStatus::MORE,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
        ]);

        assert!(matches!(
            execute_continue(&mut client).await,
            Err(crate::error::Error::SqlServerError { .. })
        ));
        assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
        assert!(!client.statement_error_completion_pending);
        assert!(matches!(
            client.next_row().await,
            Err(crate::error::Error::ProtocolError(_))
        ));
    }

    /// `Continue` is not a blanket excuse: a DONE with the error flag and no
    /// preceding ERROR is still a protocol violation.
    #[tokio::test]
    async fn continue_mode_still_rejects_an_unpaired_error_done() {
        let mut client = create_test_client_with_tokens(vec![Tokens::Done(DoneToken {
            status: DoneStatus::ERROR,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        })]);
        client.batch_error_mode = BatchErrorMode::Continue;

        assert!(matches!(
            client.advance_to_result_boundary().await,
            Err(crate::error::Error::ProtocolError(_))
        ));
    }

    /// `Abort` stays the default, so every existing caller keeps the
    /// end-at-first-error behaviour without changing a line.
    #[test]
    fn batch_error_mode_defaults_to_abort() {
        assert_eq!(ExecuteOptions::default().on_error, BatchErrorMode::Abort);
        assert_eq!(ExecuteOptions::from(()).on_error, BatchErrorMode::Abort);
        assert_eq!(
            ExecuteOptions::new()
                .on_error(BatchErrorMode::Continue)
                .on_error,
            BatchErrorMode::Continue
        );
        assert_eq!(create_test_client().batch_error_mode, BatchErrorMode::Abort);
    }

    /// The mode is per command. Every request boundary puts it back to `Abort`
    /// — `begin_command` for batches, RPCs and transaction requests, and
    /// `check_and_reconnect` for the cursor RPCs, which never call
    /// `begin_command`. Without the second, a cursor fetch after a `Continue`
    /// batch would return a server error without draining its response.
    #[tokio::test]
    async fn every_request_boundary_puts_the_error_mode_back_to_abort() {
        let mut client = create_test_client();
        client.batch_error_mode = BatchErrorMode::Continue;
        client.statement_error_completion_pending = true;
        client.last_result_row_count = Some(4);
        client.begin_command();
        assert_eq!(client.batch_error_mode, BatchErrorMode::Abort);
        assert!(!client.statement_error_completion_pending);
        assert_eq!(client.last_result_row_count(), None);

        client.batch_error_mode = BatchErrorMode::Continue;
        client.statement_error_completion_pending = true;
        client.check_and_reconnect(None, None).await.unwrap();
        assert_eq!(client.batch_error_mode, BatchErrorMode::Abort);
        assert!(!client.statement_error_completion_pending);
    }

    /// Cancellation ends the request without going through `begin_command` or
    /// `check_and_reconnect`, so the attention cleanup clears the statement-walk
    /// state itself: the cancelled statement's count is not reported, and the
    /// DONE-error allowance does not stay armed.
    #[test]
    fn attention_cleanup_clears_the_statement_walk_state() {
        let mut client = create_test_client();
        client.batch_error_mode = BatchErrorMode::Continue;
        client.statement_error_completion_pending = true;
        client
            .row_set_errors
            .push(SqlErrorInfo::from(&error_token_with_severity(16)));
        client.last_result_row_count = Some(4);

        client.normalize_after_attention();

        assert_eq!(client.batch_error_mode, BatchErrorMode::Abort);
        assert!(!client.statement_error_completion_pending);
        assert!(client.row_set_errors.is_empty());
        assert_eq!(client.last_result_row_count(), None);
    }
