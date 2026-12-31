// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

/// The same inside a row set: the errors collected there are dropped with
/// the batch, and the batch does not stay open.
#[tokio::test]
async fn a_transport_failure_inside_a_failed_row_set_closes_the_batch() {
    let mut client = create_test_client_with_tokens(vec![
        int_col_metadata(1),
        Tokens::Error(error_token_with_severity(16)),
    ]);
    assert_eq!(
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap(),
        StatementResult::Rows
    );

    assert!(matches!(
        client.next_row().await,
        Err(crate::error::Error::ConnectionClosed(_))
    ));
    assert!(!client.has_open_batch());
    assert!(client.is_connection_dead());
    assert!(client.row_set_errors.is_empty());
}

/// The pull-cursor reader has the same exit: a transport failure after a
/// row-set error closes the batch rather than leaving it open.
#[tokio::test]
async fn a_transport_failure_in_the_cursor_reader_after_a_row_set_error_closes_the_batch() {
    let mut client = create_test_client_with_tokens(vec![
        int_col_metadata(1),
        Tokens::Error(error_token_with_severity(16)),
    ]);
    assert_eq!(
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap(),
        StatementResult::Rows
    );

    assert!(matches!(
        client.next_row_cursor().await,
        Err(crate::error::Error::ConnectionClosed(_))
    ));
    assert!(!client.has_open_batch());
    assert!(client.is_connection_dead());
    assert!(client.row_set_errors.is_empty());
}

/// Every other read inside a row set — draining a paused row or PLP value
/// before the next row, pulling a column, finishing a row or its prefix,
/// reading PLP bytes — closes the batch the same way when it fails after a
/// row-set error.
#[tokio::test]
async fn every_row_set_read_failure_after_a_row_set_error_closes_the_batch() {
    fn row_paused() -> ActiveRowReadState {
        ActiveRowReadState::RowPaused(Box::new(RowPauseState {
            next_column_index: 0,
            metadata: int_column_metadata(2),
            nbc_null_bitmap: None,
            decryptor: None,
        }))
    }

    fn plp_paused() -> ActiveRowReadState {
        let metadata = mixed_lob_metadata(0);
        let Some((Some(plp_stream), _used)) =
            crate::datatypes::decoder::PlpColumnStream::try_begin_buffered(
                &metadata.columns[0],
                &4_u64.to_le_bytes(),
            )
            .unwrap()
        else {
            panic!("a known-length PLP header must yield a started stream");
        };
        ActiveRowReadState::PlpPaused(Box::new(PlpPauseState {
            row_pause_state: RowPauseState {
                next_column_index: 0,
                metadata,
                nbc_null_bitmap: None,
                decryptor: None,
            },
            plp_stream,
        }))
    }

    fn failed_row_set(state: ActiveRowReadState) -> TdsClient {
        let mut client = create_test_client();
        client.batch_error_mode = BatchErrorMode::Continue;
        client.execution_context.set_has_open_batch(true);
        client.current_metadata = Some(int_column_metadata(2));
        client.active_row_read_state = state;
        client
            .row_set_errors
            .push(SqlErrorInfo::from(&error_token_with_severity(16)));
        client
    }

    fn assert_closed(client: &TdsClient, surface: &str) {
        assert!(!client.has_open_batch(), "{surface}: batch left open");
        assert!(client.is_connection_dead(), "{surface}: not retired");
        assert!(client.row_set_errors.is_empty(), "{surface}: errors kept");
    }

    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(2);

    let mut client = failed_row_set(row_paused());
    assert!(client.next_row_cursor().await.is_err());
    assert_closed(&client, "next_row_cursor draining a paused row");

    let mut client = failed_row_set(plp_paused());
    assert!(client.next_row_cursor().await.is_err());
    assert_closed(&client, "next_row_cursor draining a paused PLP value");

    let mut client = failed_row_set(row_paused());
    assert!(client.read_row_column(1).await.is_err());
    assert_closed(&client, "read_row_column");

    let mut client = failed_row_set(row_paused());
    assert!(client.finish_row_into(&mut writer).await.is_err());
    assert_closed(&client, "finish_row_into");

    let mut client = failed_row_set(row_paused());
    assert!(client.finish_row_prefix_into(1, &mut writer).await.is_err());
    assert_closed(&client, "finish_row_prefix_into");

    let mut client = failed_row_set(plp_paused());
    assert!(client.read_active_plp_chunk(&mut [0u8; 4]).await.is_err());
    assert_closed(&client, "read_active_plp_bytes");
}

fn assert_walk_ended(client: &TdsClient) {
    assert!(!client.has_open_batch(), "batch left open");
    assert!(client.is_connection_dead(), "connection not retired");
    assert!(client.row_set_errors.is_empty(), "collected errors kept");
}

pub(super) async fn execute_continue(client: &mut TdsClient) -> TdsResult<StatementResult> {
    client
        .execute(
            "q".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
}

/// A bad token after a row-set error ends the read just as a transport
/// failure does — here an unexpected COLMETADATA, whose `UsageError` is
/// raised after the token was consumed. Both row readers close the batch.
#[tokio::test]
async fn an_unexpected_token_after_a_row_set_error_closes_the_batch() {
    fn tokens() -> Vec<Tokens> {
        vec![
            int_col_metadata(1),
            Tokens::Error(error_token_with_severity(16)),
            int_col_metadata(1),
        ]
    }

    let mut client = create_test_client_with_tokens(tokens());
    assert_eq!(
        execute_continue(&mut client).await.unwrap(),
        StatementResult::Rows
    );
    assert!(matches!(
        client.next_row().await,
        Err(crate::error::Error::UsageError(_))
    ));
    assert_walk_ended(&client);

    let mut client = create_test_client_with_tokens(tokens());
    assert_eq!(
        execute_continue(&mut client).await.unwrap(),
        StatementResult::Rows
    );
    assert!(matches!(
        client.next_row_cursor().await,
        Err(crate::error::Error::UsageError(_))
    ));
    assert_walk_ended(&client);
}

/// After a failed statement's error-flagged DONE with MORE, the walk goes
/// on; a transport failure reading what follows ends it rather than leave a
/// batch marked open that cannot be read.
#[tokio::test]
async fn a_transport_failure_after_a_completed_failed_statement_ends_the_walk() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::MORE,
            cur_cmd: CurrentCommand::None,
            row_count: 0,
        }),
    ]);

    assert!(matches!(
        execute_continue(&mut client).await,
        Err(crate::error::Error::SqlServerError { .. })
    ));
    assert!(client.has_open_batch());

    assert!(matches!(
        client.advance().await,
        Err(crate::error::Error::ConnectionClosed(_))
    ));
    assert_walk_ended(&client);
}

/// A protocol error between results — an unexpected token — ends the walk
/// too, even though `advance` reports it as a `UsageError`.
#[tokio::test]
async fn an_unexpected_token_between_results_ends_the_walk() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::MORE,
            cur_cmd: CurrentCommand::None,
            row_count: 0,
        }),
        Tokens::Order(crate::token::tokens::OrderToken {
            _order_columns: Vec::new(),
        }),
    ]);

    assert!(execute_continue(&mut client).await.is_err());
    assert!(matches!(
        client.advance().await,
        Err(crate::error::Error::UsageError(_))
    ));
    assert_walk_ended(&client);
}

/// Before the first result boundary the batch is not yet marked open, but
/// its response is already being read: a protocol error there ends a
/// `Continue` walk too, so a desynchronized stream is not reused. `Abort` is
/// unchanged.
#[tokio::test]
async fn an_unexpected_first_token_ends_a_continue_walk() {
    fn tokens() -> Vec<Tokens> {
        vec![Tokens::Order(crate::token::tokens::OrderToken {
            _order_columns: Vec::new(),
        })]
    }

    let mut client = create_test_client_with_tokens(tokens());
    assert!(matches!(
        execute_continue(&mut client).await,
        Err(crate::error::Error::UsageError(_))
    ));
    assert_walk_ended(&client);
    assert_eq!(client.batch_error_mode, BatchErrorMode::Abort);

    let mut client = create_test_client_with_tokens(tokens());
    assert!(client.execute("q".to_string(), ()).await.is_err());
    assert!(!client.is_connection_dead(), "Abort behaviour changed");
}

/// A statement error positions the client on the failure, so nothing from
/// the previous result describes it: here that result was a row set ended by
/// a DONEINPROC, which must not lead `complete_current_result` to settle an
/// RPC terminator over the failed statement's own completion tokens.
#[tokio::test]
async fn a_statement_error_clears_the_previous_results_done_in_proc_position() {
    let mut client = create_test_client_with_tokens(vec![
        int_col_metadata(1),
        Tokens::DoneInProc(DoneToken {
            status: DoneStatus::COUNT | DoneStatus::MORE,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
        Tokens::Error(error_token_with_severity(16)),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::MORE,
            cur_cmd: CurrentCommand::None,
            row_count: 0,
        }),
        int_col_metadata(1),
        done_count(CurrentCommand::Select, 0, false),
    ]);

    assert_eq!(
        execute_continue(&mut client).await.unwrap(),
        StatementResult::Rows
    );
    assert!(client.next_row().await.unwrap().is_none());
    assert!(client.current_result_ended_with_done_in_proc);

    assert!(matches!(
        client.advance().await,
        Err(crate::error::Error::SqlServerError { .. })
    ));
    assert!(client.has_open_batch());
    assert!(!client.current_result_ended_with_done_in_proc);
    assert!(!client.complete_current_result().await.unwrap());

    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    assert!(client.next_row().await.unwrap().is_none());
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
}

/// The rule does not depend on an earlier statement error: under
/// `Continue`, any read failure ends the walk.
#[tokio::test]
async fn a_read_failure_in_a_clean_continue_walk_ends_it() {
    let mut client = create_test_client_with_tokens(vec![int_col_metadata(1)]);
    assert_eq!(
        execute_continue(&mut client).await.unwrap(),
        StatementResult::Rows
    );

    assert!(matches!(
        client.next_row().await,
        Err(crate::error::Error::ConnectionClosed(_))
    ));
    assert_walk_ended(&client);
}

/// The rule itself. Under `Continue` with the batch open, a read error
/// closes it; a statement error does not; nothing changes under `Abort`.
/// The `try_*` form also exempts a `UsageError`, which those reads raise
/// only to reject a call.
#[test]
fn a_read_error_ends_only_a_continue_walk() {
    fn walking(mode: BatchErrorMode) -> TdsClient {
        let mut client = create_test_client();
        client.batch_error_mode = mode;
        client.execution_context.set_has_open_batch(true);
        client
    }
    let protocol = || crate::error::Error::ProtocolError("decode".to_string());

    let mut client = walking(BatchErrorMode::Continue);
    let _ = client.end_walk_on_read_error(protocol());
    assert!(!client.has_open_batch());
    assert!(client.is_connection_dead());

    let mut client = walking(BatchErrorMode::Continue);
    let _ = client.end_walk_on_read_error(crate::error::Error::from_sql_errors(vec![
        SqlErrorInfo::from(&error_token_with_severity(16)),
    ]));
    assert!(client.has_open_batch());
    assert!(!client.is_connection_dead());

    let mut client = walking(BatchErrorMode::Abort);
    let _ = client.end_walk_on_read_error(protocol());
    assert!(client.has_open_batch());
    assert!(!client.is_connection_dead());

    let mut client = walking(BatchErrorMode::Continue);
    let result: TdsResult<()> =
        client.end_walk_on_try_read_error(Err(UsageError("misuse".to_string())));
    assert!(matches!(result, Err(crate::error::Error::UsageError(_))));
    assert!(client.has_open_batch());

    let mut client = walking(BatchErrorMode::Continue);
    let result: TdsResult<()> = client.end_walk_on_try_read_error(Err(protocol()));
    assert!(result.is_err());
    assert!(!client.has_open_batch());
}

/// The `UsageError` exemption is for rejected calls only. A sync read that
/// had reached the transport cannot be resumed whatever its error says, so
/// a `UsageError` coming back from the transport is reported as a
/// `ProtocolError` and ends the walk.
#[test]
fn a_usage_error_from_a_sync_transport_read_still_ends_the_walk() {
    let mut transport = TestTransport::new();
    transport.sync_header_error = Some(UsageError("rejected while decoding".to_string()));
    let mut client = create_test_client_with_transport(transport);
    client.batch_error_mode = BatchErrorMode::Continue;
    client.execution_context.set_has_open_batch(true);
    client.current_metadata = Some(int_column_metadata(1));
    client.current_result_set_has_been_read_till_end = false;

    let result = client.try_next_row_cursor();

    assert!(
        matches!(&result, Err(crate::error::Error::ProtocolError(message)) if message == "rejected while decoding"),
        "{result:?}"
    );
    assert!(!client.has_open_batch());
    assert!(client.is_connection_dead());
}

/// A row read that consumed bytes and then hit a protocol violation ends a
/// `Continue` walk, whichever surface met it: a resumed row returning a
/// control token or pausing where it must not, a column pull that decoded
/// nothing, a paused row drained into a bad token.
#[tokio::test]
async fn a_protocol_error_in_a_resumed_row_read_ends_the_walk() {
    fn paused() -> RowPauseState {
        RowPauseState {
            next_column_index: 0,
            metadata: int_column_metadata(2),
            nbc_null_bitmap: None,
            decryptor: None,
        }
    }

    fn walking(resume: RowReadResult) -> TdsClient {
        let mut transport = TestTransport::new();
        transport.resume_results.push_back(resume);
        let mut client = create_test_client_with_transport(transport);
        client.batch_error_mode = BatchErrorMode::Continue;
        client.execution_context.set_has_open_batch(true);
        client.current_metadata = Some(int_column_metadata(2));
        client.active_row_read_state = ActiveRowReadState::RowPaused(Box::new(paused()));
        client
    }

    fn assert_ended(client: &TdsClient, surface: &str) {
        assert!(!client.has_open_batch(), "{surface}: batch left open");
        assert!(client.is_connection_dead(), "{surface}: not retired");
    }
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(2);

    let mut client = walking(RowReadResult::Token(done_no_more()));
    assert!(client.finish_row_into(&mut writer).await.is_err());
    assert_ended(&client, "finish_row_into, control token");

    let mut client = walking(RowReadResult::RowPaused(paused()));
    assert!(client.finish_row_into(&mut writer).await.is_err());
    assert_ended(&client, "finish_row_into, pause");

    let mut client = walking(RowReadResult::Token(done_no_more()));
    assert!(client.finish_row_prefix_into(1, &mut writer).await.is_err());
    assert_ended(&client, "finish_row_prefix_into, control token");

    let mut client = walking(RowReadResult::Token(done_no_more()));
    assert!(client.read_row_column(1).await.is_err());
    assert_ended(&client, "read_row_column, control token");

    // The mock writes nothing, so the column pull decodes no value.
    let mut client = walking(RowReadResult::RowWritten);
    assert!(client.read_row_column(1).await.is_err());
    assert_ended(&client, "read_row_column, no value");

    let mut client = walking(RowReadResult::Token(int_col_metadata(1)));
    assert!(client.next_row_cursor().await.is_err());
    assert_ended(&client, "next_row_cursor draining a paused row");

    // A token the handler absorbs without ending the row cannot finish a resume.
    let mut client = walking(RowReadResult::Token(Tokens::Order(
        crate::token::tokens::OrderToken {
            _order_columns: Vec::new(),
        },
    )));
    assert!(client.next_row_cursor().await.is_err());
    assert_ended(&client, "next_row_cursor, resume ended on a non-row token");

    // A PLP drain that reads nothing before the stream ends.
    let metadata = mixed_lob_metadata(0);
    let Some((Some(plp_stream), _used)) =
        crate::datatypes::decoder::PlpColumnStream::try_begin_buffered(
            &metadata.columns[0],
            &4_u64.to_le_bytes(),
        )
        .unwrap()
    else {
        panic!("a known-length PLP header must yield a started stream");
    };
    let mut transport = TestTransport::new();
    transport.plp_read_results.push_back(0);
    let mut client = create_test_client_with_transport(transport);
    client.batch_error_mode = BatchErrorMode::Continue;
    client.execution_context.set_has_open_batch(true);
    client.current_metadata = Some(Arc::clone(&metadata));
    client.active_row_read_state = ActiveRowReadState::PlpPaused(Box::new(PlpPauseState {
        row_pause_state: RowPauseState {
            next_column_index: 0,
            metadata,
            nbc_null_bitmap: None,
            decryptor: None,
        },
        plp_stream,
    }));
    assert!(matches!(
        client.next_row_cursor().await,
        Err(crate::error::Error::ProtocolError(_))
    ));
    assert_ended(&client, "next_row_cursor, PLP drain without progress");
}

/// Misuse rejected before anything is read leaves a continued row set as it
/// was: the batch stays open and the connection healthy.
#[tokio::test]
async fn a_rejected_call_after_a_row_set_error_keeps_the_batch() {
    let mut client = create_test_client();
    client.batch_error_mode = BatchErrorMode::Continue;
    client.execution_context.set_has_open_batch(true);
    client.current_metadata = Some(int_column_metadata(1));
    client.active_row_read_state = ActiveRowReadState::RowPaused(Box::new(RowPauseState {
        next_column_index: 0,
        metadata: int_column_metadata(1),
        nbc_null_bitmap: None,
        decryptor: None,
    }));
    client
        .row_set_errors
        .push(SqlErrorInfo::from(&error_token_with_severity(16)));
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(1);

    assert!(matches!(
        client.next_row_into(&mut writer).await,
        Err(crate::error::Error::UsageError(_))
    ));
    assert!(client.has_open_batch());
    assert!(!client.is_connection_dead());
    assert_eq!(client.row_set_errors.len(), 1);
}

/// The "next DONE completes the failed statement" flag belongs to that DONE.
/// When a new row set starts first, the flag is dropped, so a later DML count
/// is still surfaced.
#[tokio::test]
async fn a_row_set_after_a_statement_error_does_not_hide_a_later_count() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        int_col_metadata(1),
        done_count(CurrentCommand::Select, 0, true),
        done_count(CurrentCommand::Update, 3, false),
    ]);

    assert!(
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .is_err()
    );
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    assert!(client.next_row().await.unwrap().is_none());
    assert_eq!(
        client.advance().await.unwrap(),
        StatementResult::NoRows {
            rows_affected: Some(3)
        }
    );
}

/// The first DONE after a returned error completes that statement even
/// when it is a counted DONEINPROC — which the error-chain rule, scoped to
/// DONEPROC and plain DONE, does not cover. The DML after it still surfaces.
#[tokio::test]
async fn a_counted_done_in_proc_completing_a_failed_statement_is_not_surfaced() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        Tokens::DoneInProc(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::COUNT | DoneStatus::MORE,
            cur_cmd: CurrentCommand::Insert,
            row_count: 2,
        }),
        done_count(CurrentCommand::Update, 3, false),
    ]);
    client.batch_error_mode = BatchErrorMode::Continue;

    assert!(client.advance_to_result_boundary().await.is_err());
    assert!(matches!(
        client.advance_to_result_boundary().await.unwrap(),
        ResultBoundaryKind::NoRows {
            rows_affected: Some(3)
        }
    ));
}

/// Inside a row set the collected errors are bounded too: a server that
/// keeps sending ERROR before the row set's DONE retires the connection.
#[tokio::test]
async fn an_endless_run_of_errors_inside_a_row_set_is_bounded() {
    let mut tokens = vec![int_col_metadata(1)];
    tokens.extend(
        std::iter::repeat_with(|| Tokens::Error(error_token_with_severity(16)))
            .take(MAX_ERRORS_PER_FAILED_STATEMENT + 2),
    );
    let mut client = create_test_client_with_tokens(tokens);
    assert_eq!(
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap(),
        StatementResult::Rows
    );

    assert!(matches!(
        client.next_row().await,
        Err(crate::error::Error::ProtocolError(_))
    ));
    assert!(client.is_connection_dead());
    assert!(!client.has_open_batch());
    assert!(client.row_set_errors.is_empty());
}

/// The text bound applies inside a row set too, and abandoning the
/// statement clears what it was holding.
#[tokio::test]
async fn the_text_of_errors_inside_a_row_set_is_bounded() {
    let runaway = MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT / LONG_ERROR_MESSAGE_UNITS + 2;
    let mut tokens = vec![int_col_metadata(1)];
    tokens.extend(
        std::iter::repeat_with(|| {
            Tokens::Error(error_token_with_message_units(LONG_ERROR_MESSAGE_UNITS))
        })
        .take(runaway),
    );
    let mut client = create_test_client_with_tokens(tokens);
    assert_eq!(
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap(),
        StatementResult::Rows
    );

    match client.next_row().await {
        Err(crate::error::Error::ProtocolError(message)) => {
            assert!(message.contains("Too much ERROR text"), "{message}");
        }
        other => panic!("expected the text bound, got {other:?}"),
    }
    assert!(client.is_connection_dead());
    assert!(!client.has_open_batch());
    assert!(client.row_set_errors.is_empty());
    assert_eq!(client.row_set_error_bytes, 0);
}

/// And so is the total run: one error inside a row set followed by INFO that
/// never reaches a DONE stops at the token bound.
#[tokio::test]
async fn an_endless_run_of_info_after_a_row_set_error_is_bounded() {
    let mut tokens = vec![
        int_col_metadata(1),
        Tokens::Error(error_token_with_severity(16)),
    ];
    tokens.extend((0..100_001).map(|n| info_token(n, 0, "message")));
    let mut client = create_test_client_with_tokens(tokens);
    assert_eq!(
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap(),
        StatementResult::Rows
    );

    assert!(matches!(
        client.next_row().await,
        Err(crate::error::Error::ProtocolError(_))
    ));
    assert!(client.is_connection_dead());
    assert!(!client.has_open_batch());
}

/// `advance` moves past the row set, so its count no longer applies —
/// whether the rows were read or drained by `advance` itself, and also
/// when the batch has already ended.
#[tokio::test]
async fn advance_clears_the_previous_row_set_count() {
    let mut client = create_test_client_with_tokens(vec![
        int_col_metadata(1),
        done_count(CurrentCommand::Select, 2, false),
    ]);
    client.execute("q".to_string(), ()).await.unwrap();
    assert!(client.next_row().await.unwrap().is_none());
    assert_eq!(client.last_result_row_count(), Some(2));
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
    assert_eq!(client.last_result_row_count(), None);

    let mut client = create_test_client_with_tokens(vec![
        int_col_metadata(1),
        done_count(CurrentCommand::Select, 2, false),
    ]);
    client.execute("q".to_string(), ()).await.unwrap();
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
    assert_eq!(
        client.last_result_row_count(),
        None,
        "a row set drained by advance does not report its count"
    );
}

/// If a later ERROR of the same statement is fatal, the whole run drains
/// and closes as `Abort` would, and the earlier errors are not lost.
#[tokio::test]
async fn a_fatal_error_after_a_statement_error_still_closes_the_batch() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        Tokens::Error(error_token_with_severity(FATAL_ERROR_SEVERITY)),
        done_no_more(),
    ]);
    client.batch_error_mode = BatchErrorMode::Continue;

    match client.advance_to_result_boundary().await {
        Err(crate::error::Error::SqlServerError { diagnostics }) => {
            assert_eq!(diagnostics.errors.len(), 2);
        }
        other => panic!("expected SqlServerError, got {other:?}"),
    }
    assert!(client.is_connection_dead());
    assert!(!client.has_open_batch());
    assert!(client.parked_token.is_none());
}

/// The default still ends the batch at the first error: the rest of the
/// response is drained, so the result after the error is gone and the batch
/// is closed.
#[tokio::test]
async fn abort_still_drains_the_batch_at_the_first_error() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::MORE,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
        int_col_metadata(1),
        done_count(CurrentCommand::Select, 0, false),
    ]);

    let first = client.execute("q".to_string(), ()).await;

    assert!(matches!(
        first,
        Err(crate::error::Error::SqlServerError { .. })
    ));
    assert!(!client.has_open_batch());
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
    assert!(!client.is_connection_dead());
}

/// An error inside a row set is returned by `next_row` once the DONE ending
/// the row set arrives, together with every other ERROR the statement sent.
/// The row set is then finished, and `advance` moves to the next result.
#[tokio::test]
async fn an_error_inside_a_row_set_comes_from_next_row_and_advance_moves_past_it() {
    let mut client = create_test_client_with_tokens(vec![
        int_col_metadata(1),
        Tokens::Error(error_token_with_severity(16)),
        info_token(3621, 0, "The statement has been terminated."),
        Tokens::Error(error_token_with_severity(16)),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::MORE,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
        int_col_metadata(1),
        done_count(CurrentCommand::Select, 0, false),
    ]);

    assert_eq!(
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap(),
        StatementResult::Rows
    );
    match client.next_row().await {
        Err(crate::error::Error::SqlServerError { diagnostics }) => {
            assert_eq!(diagnostics.errors.len(), 2, "one statement, one Err");
        }
        other => panic!("expected SqlServerError, got {other:?}"),
    }
    assert!(client.has_open_batch());
    assert!(
        client.next_row().await.unwrap().is_none(),
        "the failed row set is finished"
    );
    assert_eq!(client.take_info_messages().len(), 1);

    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    assert!(client.next_row().await.unwrap().is_none());
    assert_eq!(client.last_result_row_count(), Some(0));
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
}

/// `close_query` normally stops at an `Err`, because under `Abort` the error
/// already drained the batch. Under `Continue` it has not, so stopping would
/// clear the batch over unread tokens. The drain goes on to the end, and the
/// error it skipped is returned rather than lost.
#[tokio::test]
async fn close_query_drains_past_errors_under_continue() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::MORE,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
        Tokens::Error(crate::token::tokens::ErrorToken {
            number: 50001,
            state: 1,
            severity: 16,
            message: "skipped".to_string(),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 1,
        }),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::MORE,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
        int_col_metadata(1),
        done_count(CurrentCommand::Select, 0, true),
        Tokens::Error(crate::token::tokens::ErrorToken {
            number: 50002,
            state: 1,
            severity: 16,
            message: "also skipped".to_string(),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 1,
        }),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
    ]);
    assert!(
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .is_err()
    );

    // Two skipped errors, with a row set between them: stopping at the first
    // would leave the rest of the batch unread and lose the second.
    match client.close_query().await {
        Err(crate::error::Error::SqlServerError { diagnostics }) => {
            let numbers: Vec<u32> = diagnostics.errors.iter().map(|e| e.number).collect();
            assert_eq!(numbers, vec![50001, 50002]);
        }
        other => panic!("expected the skipped error, got {other:?}"),
    }
    assert!(!client.has_open_batch());
    // The request is over: nothing from its statement walk carries on.
    assert_eq!(client.batch_error_mode, BatchErrorMode::Abort);
    assert!(!client.statement_error_completion_pending);
    assert!(!client.failed_statement_done_pending);
    assert!(
        !client.is_connection_dead(),
        "a statement error is not a reason to retire the connection"
    );
}

/// A batch of failing statements built for `close_query` to drain: one
/// failure that `execute` returns, then `skipped` more, each with its own
/// error number from 1 and a message of `units` characters.
fn batch_of_failing_statements(skipped: u32, units: usize) -> Vec<Tokens> {
    let mut tokens = Vec::new();
    for number in 0..=skipped {
        tokens.push(Tokens::Error(crate::token::tokens::ErrorToken {
            number,
            ..error_token_with_message_units(units)
        }));
        tokens.push(Tokens::Done(DoneToken {
            status: if number == skipped {
                DoneStatus::ERROR
            } else {
                DoneStatus::ERROR | DoneStatus::MORE
            },
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }));
    }
    tokens
}

async fn close_query_after_a_failing_first_statement(tokens: Vec<Tokens>) -> (TdsClient, Vec<u32>) {
    let mut client = create_test_client_with_tokens(tokens);
    assert!(
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .is_err()
    );
    let numbers = match client.close_query().await {
        Err(crate::error::Error::SqlServerError { diagnostics }) => {
            diagnostics.errors.iter().map(|e| e.number).collect()
        }
        other => panic!("expected the skipped errors, got {other:?}"),
    };
    (client, numbers)
}

/// A batch can hold any number of failing statements, so the errors a
/// drain keeps are bounded: the first ones, up to the per-statement count.
/// The drain itself still reaches the end, so the connection stays usable.
#[tokio::test]
async fn close_query_keeps_at_most_the_error_bound_from_a_long_batch() {
    let skipped = MAX_ERRORS_PER_FAILED_STATEMENT as u32 + 5;
    let (client, numbers) =
        close_query_after_a_failing_first_statement(batch_of_failing_statements(skipped, 10)).await;

    let expected: Vec<u32> = (1..=MAX_ERRORS_PER_FAILED_STATEMENT as u32).collect();
    assert_eq!(numbers, expected, "the first errors, in order");
    assert!(!client.has_open_batch(), "the drain reached the end");
    assert!(!client.is_connection_dead());
}

/// And by their text: long messages stop being kept at the text bound,
/// well before the count is reached.
#[tokio::test]
async fn close_query_keeps_at_most_the_error_text_bound_from_a_long_batch() {
    let skipped = (MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT / LONG_ERROR_MESSAGE_UNITS) as u32 + 5;
    let (client, numbers) = close_query_after_a_failing_first_statement(
        batch_of_failing_statements(skipped, LONG_ERROR_MESSAGE_UNITS),
    )
    .await;

    let per_error = LONG_ERROR_MESSAGE_UNITS + "test-server".len();
    let fit = (MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT / per_error) as u32;
    assert!(fit < skipped);
    let expected: Vec<u32> = (1..=fit).collect();
    assert_eq!(numbers, expected, "the first errors that fit, in order");
    assert!(!client.has_open_batch(), "the drain reached the end");
    assert!(!client.is_connection_dead());
}

/// Once an error is dropped, so is every later one, even one small enough
/// to fit: the caller gets a prefix of the errors, never a gap.
#[test]
fn skipped_errors_keep_a_prefix() {
    let error = |message: String| SqlErrorInfo {
        message,
        state: 1,
        class: 16,
        number: 1,
        server_name: None,
        proc_name: None,
        line_number: None,
        ..Default::default()
    };
    let mut skipped = SkippedErrors::default();
    skipped.keep(vec![
        error("x".repeat(MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT - 1)),
        error("too long to fit".to_string()),
        error(String::new()),
    ]);

    assert_eq!(skipped.errors.len(), 1);
    assert_eq!(skipped.dropped, 2);
}

/// A RESETCONNECTION acknowledgement arriving in a `Continue` batch's
/// response is not a request boundary, so it leaves that batch's mode alone.
#[tokio::test]
async fn reset_ack_does_not_change_the_error_mode_of_its_response() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::EnvChange(crate::token::tokens::EnvChangeToken {
            sub_type: EnvChangeTokenSubType::ResetConnection,
            change_type: crate::token::tokens::EnvChangeContainer::from((0u32, 0u32)),
        }),
        Tokens::Error(error_token_with_severity(16)),
        done_more(),
        int_col_metadata(1),
    ]);
    client.batch_error_mode = BatchErrorMode::Continue;

    assert!(matches!(
        client.advance_to_result_boundary().await,
        Err(crate::error::Error::SqlServerError { .. })
    ));
    assert_eq!(client.batch_error_mode, BatchErrorMode::Continue);
    assert!(matches!(
        client.advance_to_result_boundary().await.unwrap(),
        ResultBoundaryKind::RowSet(_)
    ));
}

/// Divergence pin: msodbcsql excludes `SQLFETCHCURSOR` (0x21) and `SQLDBCC`
/// (0xe6) alongside `SQLSELECT`; this driver excludes only `SQLSELECT`,
/// matching .NET SqlClient. Neither value is modelled, so a `DONE_COUNT`
/// carrying one parses as `None` and *is* reported as an update count.
/// Fails the moment someone adopts the msodbcsql-only exclusions, forcing
/// that `SQLRowCount` change to be deliberate rather than incidental.
#[tokio::test]
async fn done_count_for_msodbcsql_only_exclusions_is_an_update_count() {
    for raw in [0x21u16, 0xe6] {
        let cmd = CurrentCommand::try_from(raw).unwrap();
        let mut client = create_test_client_with_tokens(vec![done_count(cmd, 3, false)]);

        let result = client
            .execute("EXEC sp_cursorfetch @handle".to_string(), ())
            .await
            .unwrap();

        assert_eq!(
            result,
            StatementResult::NoRows {
                rows_affected: Some(3)
            },
            "raw cur_cmd {raw:#x}"
        );
        assert_eq!(client.last_rows_affected(), 3, "raw cur_cmd {raw:#x}");
        assert_eq!(
            client.take_dml_result_counts(),
            vec![3],
            "raw cur_cmd {raw:#x}"
        );
    }
}

/// The only path where `saw_message` and `has_count` land on the *same* DONE:
/// a warning raised by the assignment itself. The result must still surface
/// so the message is visible, but must carry no row count — this PR changed
/// `rows_affected` here from `Some(1)` to `None`.
///
/// A genuine `UPDATE` precedes the assignment so the assertion is real: with
/// a bare assignment `last_rows_affected` is still `-1` from `begin_command`
/// and would pass even if the message-only branch leaked a prior count.
///
/// Live capture for
/// `UPDATE #t SET v = v; DECLARE @x int; SELECT @x = MAX(v) FROM #t; SELECT 5 AS a;`
/// where `#t.v` contains a NULL:
/// ```text
/// DONE status=MORE|COUNT cur_cmd=Update row_count=2
/// INFO 8153 "Warning: Null value is eliminated by an aggregate or other SET operation."
/// DONE status=MORE|COUNT cur_cmd=Select row_count=1
/// COLMETADATA(1) + row
/// ```
/// msodbcsql reports `rowcount=2`, then `rowcount=-1`, then `rowcount=-1`.
#[tokio::test]
async fn execute_surfaces_assignment_warning_without_rowcount() {
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Update, 2, true),
        info_token(
            8153,
            0,
            "Warning: Null value is eliminated by an aggregate or other SET operation.",
        ),
        done_count(CurrentCommand::Select, 1, true),
        int_col_metadata(1),
    ]);

    let first = client
        .execute(
            "UPDATE #t SET v = v; DECLARE @x int; SELECT @x = MAX(v) FROM #t; SELECT 5 AS a;"
                .to_string(),
            (),
        )
        .await
        .unwrap();
    assert_eq!(
        first,
        StatementResult::NoRows {
            rows_affected: Some(2)
        }
    );
    assert_eq!(client.last_rows_affected(), 2);

    let second = client.advance().await.unwrap();
    assert_eq!(
        second,
        StatementResult::NoRows {
            rows_affected: None
        }
    );
    assert_eq!(
        client.last_rows_affected(),
        -1,
        "the UPDATE's count must not leak into the message-only result"
    );

    let third = client.advance().await.unwrap();
    assert_eq!(third, StatementResult::Rows);
    assert_eq!(
        client
            .get_current_metadata()
            .map(|m| m.columns.len())
            .unwrap_or(0),
        1
    );
}

/// A genuine DML count following an assignment is still reported.
#[tokio::test]
async fn execute_keeps_update_count_after_select_count() {
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Select, 1, true),
        done_count(CurrentCommand::Update, 2, true),
        int_col_metadata(1),
    ]);

    let first = client
        .execute(
            "DECLARE @x int = 1; UPDATE t SET v = v; SELECT * FROM t;".to_string(),
            (),
        )
        .await
        .unwrap();
    assert_eq!(
        first,
        StatementResult::NoRows {
            rows_affected: Some(2)
        }
    );
    assert_eq!(client.last_rows_affected(), 2);
    assert_eq!(client.take_dml_result_counts(), vec![2]);

    let second = client.advance().await.unwrap();
    assert_eq!(second, StatementResult::Rows);
}

/// `SELECT ... INTO` reports DONE_COUNT with no CurCmd, which is a genuine
/// update count and must survive the SQLSELECT filter.
#[tokio::test]
async fn execute_keeps_select_into_count() {
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::None, 1, true),
        int_col_metadata(1),
    ]);

    let first = client
        .execute("SELECT 1 AS a INTO #t; SELECT * FROM #t;".to_string(), ())
        .await
        .unwrap();
    assert_eq!(
        first,
        StatementResult::NoRows {
            rows_affected: Some(1)
        }
    );
    assert_eq!(client.last_rows_affected(), 1);
    assert_eq!(client.take_dml_result_counts(), vec![1]);
}

#[tokio::test]
async fn advance_end_when_no_open_batch() {
    let mut client = create_test_client();
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
}

/// Regression test for a hang: after positioning on the batch's final row
/// set, calling `advance` without reading its rows must drain
/// them, observe the terminal DONE (which closes the batch), and return
/// `End` — instead of issuing another token read that would block forever on
/// an already-finished batch. The whole exchange is bounded by a timeout so a
/// regression surfaces as a test failure rather than a hung suite.
#[tokio::test]
async fn move_to_next_statement_end_after_draining_final_rowset() {
    // A single row-returning statement: COLMETADATA then a terminal DONE.
    let mut client = create_test_client_with_tokens(vec![empty_col_metadata(), done_no_more()]);

    let first = tokio::time::timeout(
        Duration::from_secs(5),
        client.execute("SELECT 1;".to_string(), ()),
    )
    .await
    .expect("execute should not hang")
    .unwrap();
    assert_eq!(first, StatementResult::Rows);

    // Advance without fetching any rows: the drain consumes the terminal
    // DONE and the call must report end-of-batch rather than block.
    let next = tokio::time::timeout(Duration::from_secs(5), client.advance())
        .await
        .expect("advance must not hang after draining the final row set")
        .unwrap();
    assert_eq!(next, StatementResult::End);
}

#[test]
fn caller_zero_timeout_becomes_explicit_infinite_budget() {
    let budget = TdsClient::deduct_timeout(Some(0), Duration::ZERO);
    assert_eq!(budget, CommandTimeoutBudget::None);
    let resolved = budget.into_timeout().unwrap();
    assert_eq!(resolved.seconds(), None);
    assert_eq!(resolved.duration(), None);
}

#[test]
fn cursor_poll_resolves_ready_without_fallback() {
    let mut calls = 0;
    let value = CursorPoll::Ready(7).resolve::<()>(|| {
        calls += 1;
        Ok(9)
    });

    assert_eq!(value, Ok(7));
    assert_eq!(calls, 0);
}

#[test]
fn cursor_poll_resolves_pending_with_one_fallback() {
    let mut calls = 0;
    let value = CursorPoll::Pending.resolve::<()>(|| {
        calls += 1;
        Ok(9)
    });

    assert_eq!(value, Ok(9));
    assert_eq!(calls, 1);
}

#[test]
fn sync_cursor_attempt_reads_buffered_header_and_columns_in_order() {
    let metadata = int_column_metadata(2);
    let mut transport = TestTransport::new();
    transport.sync_header_available = true;
    transport.sync_columns = VecDeque::from([ColumnValues::Int(10), ColumnValues::Int(20)]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;

    assert_eq!(
        client.try_next_row_cursor().unwrap(),
        CursorPoll::Ready(true)
    );
    assert_eq!(
        client.try_read_row_column(0).unwrap(),
        CursorPoll::Ready(CursorColumn::Value {
            value: ColumnValues::Int(10),
            variant_base: None,
        })
    );
    assert_eq!(
        client.try_read_row_column(1).unwrap(),
        CursorPoll::Ready(CursorColumn::Value {
            value: ColumnValues::Int(20),
            variant_base: None,
        })
    );
    assert_eq!(
        client.try_read_row_column(1).unwrap(),
        CursorPoll::Ready(CursorColumn::RowEnded)
    );
}

#[tokio::test]
async fn sync_peek_parks_the_buffered_row_for_the_next_cursor_call() {
    let metadata = int_column_metadata(1);
    let mut transport = TestTransport::new();
    transport.sync_header_available = true;
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;

    assert_eq!(
        client.try_peek_past_current_row().unwrap(),
        CursorPoll::Ready(true)
    );
    assert!(client.row_already_positioned);

    assert!(client.next_row_cursor().await.unwrap());
    assert!(!client.row_already_positioned);
}

#[tokio::test]
async fn sync_cursor_claims_parked_rows_without_advancing() {
    let expected = [42_i32, 84_i32];
    let mut payload = vec![0xff];
    for value in expected {
        payload.push(TokenType::Row as u8);
        payload.extend_from_slice(&value.to_le_bytes());
    }
    let mut packet = TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport = create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(int_column_metadata(1));
    client.current_result_set_has_been_read_till_end = false;

    for value in expected {
        for _ in 0..2 {
            assert_eq!(
                client.try_peek_past_current_row().unwrap(),
                CursorPoll::Ready(true)
            );
            assert!(client.row_already_positioned);
        }
        assert_eq!(
            client.try_next_row_cursor().unwrap(),
            CursorPoll::Ready(true)
        );
        assert!(!client.row_already_positioned);
        assert_eq!(client.try_next_row_cursor().unwrap(), CursorPoll::Pending);
        assert_eq!(
            client.try_read_row_column(0).unwrap(),
            CursorPoll::Ready(CursorColumn::Value {
                value: ColumnValues::Int(value),
                variant_base: None,
            })
        );
    }
    assert_eq!(client.try_next_row_cursor().unwrap(), CursorPoll::Pending);
}

pub(super) fn tail_done_bytes(kind: TokenType, status: DoneStatus) -> Vec<u8> {
    let mut bytes = vec![kind as u8];
    bytes.extend_from_slice(&status.bits().to_le_bytes());
    bytes.extend_from_slice(&(CurrentCommand::Select as u16).to_le_bytes());
    bytes.extend_from_slice(&1_u64.to_le_bytes());
    bytes
}

fn tail_info_bytes(message: &str) -> Vec<u8> {
    let text = crate::test_packet_support::encode_utf16_le(message);
    let mut body = Vec::new();
    body.extend_from_slice(&50_000_u32.to_le_bytes());
    body.extend_from_slice(&[1, 10]);
    body.extend_from_slice(&u16::try_from(text.len() / 2).unwrap().to_le_bytes());
    body.extend_from_slice(&text);
    body.extend_from_slice(&[0, 0]);
    body.extend_from_slice(&7_u32.to_le_bytes());
    let mut bytes = vec![TokenType::Info as u8];
    bytes.extend_from_slice(&u16::try_from(body.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(&body);
    bytes
}

/// The tokens after `SELECT ?` run through `sp_execute`'s last row.
fn rpc_row_set_tail() -> Vec<u8> {
    let mut tail = tail_info_bytes("tail");
    tail.extend(tail_done_bytes(
        TokenType::DoneInProc,
        DoneStatus::MORE | DoneStatus::COUNT,
    ));
    tail.push(TokenType::ReturnStatus as u8);
    tail.extend_from_slice(&0_i32.to_le_bytes());
    tail.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL));
    tail
}

/// A client positioned after the last row of a one-INT result set, reading
/// `packets` (the first byte of the first is a primer the setup consumes).
async fn client_after_last_row(packets: &[Vec<u8>]) -> TdsClient {
    let mut transport = create_network_transport_with_data(&packets.concat());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(int_column_metadata(1));
    client.current_result_set_has_been_read_till_end = false;
    client.execution_context.set_has_open_batch(true);
    client
}

fn tail_packet(payload: &[u8], last: bool) -> Vec<u8> {
    let mut packet = TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    packet.append_bytes(payload);
    if !last {
        packet.continuation();
    }
    packet.build()
}

#[tokio::test]
async fn sync_tail_reads_a_buffered_rpc_tail_like_async() {
    let mut payload = vec![0xff];
    payload.extend(rpc_row_set_tail());
    let mut client = client_after_last_row(&[tail_packet(&payload, true)]).await;

    assert_eq!(
        client.try_peek_past_current_row().unwrap(),
        CursorPoll::Ready(false)
    );
    assert!(client.current_result_set_has_been_read_till_end);
    assert!(client.current_result_ended_with_done_in_proc);
    assert_eq!(client.last_result_row_count, Some(1));
    assert!(client.has_open_batch());
    assert_eq!(client.take_info_messages().len(), 1);

    assert_eq!(
        client.try_complete_current_result().unwrap(),
        CursorPoll::Ready(true)
    );
    assert!(!client.has_open_batch());
    assert_eq!(client.get_return_status(), Some(0));
}

/// Buffered sync tail consumption (`try_end_row_set_from_buffer` in `rows.rs`
/// and `try_complete_current_result` in `response.rs`) must forward
/// `ends_response` accurately so `[MC-SMP]` transitions to `SmpSettlement::Tail`
/// only when a non-EOM packet delivers the final `DONE` / `DONEPROC`, never on
/// `INFO`, `DONEINPROC`, or `DONE` with `MORE`.
#[tokio::test(start_paused = true)]
async fn sync_buffered_tail_tracks_smp_ends_response_across_rows_and_rpc() {
    use crate::connection::transport::network_transport::{
        NetworkTransport, SmpSettlement, SmpTransportTemplate,
    };
    use crate::connection::transport::smp::{
        INITIAL_SMP_WINDOW, SMP_HEADER_SIZE, SmpHeader, SmpMultiplexer,
    };
    use crate::core::EncryptionSetting;
    use crate::io::reader_writer::NetworkWriter;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    async fn smp_client_after_last_row(payload: &[u8]) -> (TdsClient, tokio::io::DuplexStream) {
        let (client_side, mut server_side) = duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
        let session = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server_side.read_exact(&mut syn).await.unwrap();
        let template = SmpTransportTemplate {
            encryption: None,
            packet_size: 4096,
            server_spid: 0,
            encryption_setting: EncryptionSetting::PreferOff,
            use_tds74_tls_wrapping: false,
            column_encryption_supported: false,
            data_classification_version: None,
        };
        let mut transport = NetworkTransport::from_smp_session(session, &template);
        let req = TestPacketBuilder::new(crate::message::messages::PacketType::SqlBatch)
            .append_bytes(b"req")
            .build();
        transport.send(&req).await.unwrap();

        let packet = tail_packet(payload, false);
        let mut raw_hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, packet.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut raw_hdr);
        server_side.write_all(&raw_hdr).await.unwrap();
        server_side.write_all(&packet).await.unwrap();

        assert_eq!(transport.read_byte().await.unwrap(), 0xff);
        let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
        client.current_metadata = Some(int_column_metadata(1));
        client.current_result_set_has_been_read_till_end = false;
        client.execution_context.set_has_open_batch(true);
        (client, server_side)
    }

    // 1. RPC tail: INFO + DONEINPROC(MORE) must NOT end response; RETURNSTATUS
    // + final DONEPROC MUST end response (`Tail`).
    {
        let mut payload = vec![0xff];
        payload.extend(rpc_row_set_tail());
        let (mut client, _server) = smp_client_after_last_row(&payload).await;
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            SmpSettlement::Attention
        );

        assert_eq!(
            client.try_peek_past_current_row().unwrap(),
            CursorPoll::Ready(false)
        );
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            SmpSettlement::Attention,
            "INFO + DONEINPROC must not mark response_done"
        );

        assert_eq!(
            client.try_complete_current_result().unwrap(),
            CursorPoll::Ready(true)
        );
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            SmpSettlement::Tail,
            "final DONEPROC in try_complete_current_result must mark response_done"
        );
    }

    // 2. Row set ending with plain DONE(MORE) or DONEPROC(RPC_IN_BATCH) must
    // keep `Attention`, whereas plain final DONE must mark `Tail` (`rows.rs`
    // `Self::done_ends_response(&done, in_proc)`).
    for (token, expected, label) in [
        (
            tail_done_bytes(TokenType::DoneInProc, DoneStatus::FINAL),
            SmpSettlement::Attention,
            "final DONEINPROC never ends response",
        ),
        (
            tail_done_bytes(TokenType::DoneProc, DoneStatus::RPC_IN_BATCH),
            SmpSettlement::Attention,
            "DONEPROC with RPC_IN_BATCH does not end response",
        ),
        (
            tail_done_bytes(TokenType::Done, DoneStatus::MORE),
            SmpSettlement::Attention,
            "DONE with MORE does not end response",
        ),
        (
            tail_done_bytes(TokenType::Done, DoneStatus::FINAL),
            SmpSettlement::Tail,
            "final DONE ends response",
        ),
    ] {
        let mut payload = vec![0xff];
        payload.extend(tail_info_bytes("info"));
        payload.extend(token);
        let (mut client, _server) = smp_client_after_last_row(&payload).await;
        assert_eq!(
            client.try_peek_past_current_row().unwrap(),
            CursorPoll::Ready(false),
            "{label}"
        );
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            expected,
            "{label}"
        );
    }
}

/// A tail split across packets cannot be read from the buffer: the sync
/// attempt consumes nothing and the async path reads all of it.
#[tokio::test]
async fn sync_tail_split_across_packets_falls_back_to_async() {
    let mut stream = vec![0xff];
    stream.extend(rpc_row_set_tail());
    let info_len = tail_info_bytes("tail").len();
    let done_in_proc_end = 1 + info_len + 13;
    // Split inside the INFO, inside the DONEINPROC, and inside the DONEPROC.
    for split in [1 + info_len / 2, done_in_proc_end - 4, stream.len() - 3] {
        let packets = [
            tail_packet(&stream[..split], false),
            tail_packet(&stream[split..], true),
        ];
        let mut client = client_after_last_row(&packets).await;

        let peek = client.try_peek_past_current_row().unwrap();
        if split < done_in_proc_end {
            assert_eq!(peek, CursorPoll::Pending, "split at {split}");
            assert!(!client.current_result_set_has_been_read_till_end);
            assert!(client.info_messages.is_empty(), "split at {split}");
            assert!(!client.peek_past_current_row().await.unwrap());
        } else {
            assert_eq!(peek, CursorPoll::Ready(false), "split at {split}");
        }
        assert_eq!(client.take_info_messages().len(), 1, "split at {split}");

        if split == stream.len() - 3 {
            assert_eq!(
                client.try_complete_current_result().unwrap(),
                CursorPoll::Pending
            );
            assert_eq!(client.get_return_status(), None);
            assert!(client.has_open_batch());
        }
        assert!(client.complete_current_result().await.unwrap());
        assert_eq!(client.get_return_status(), Some(0), "split at {split}");
    }
}

/// Tokens the async path parks or processes beyond the plain tail keep it.
#[tokio::test]
async fn sync_tail_leaves_other_tokens_to_async() {
    let error_done = tail_done_bytes(TokenType::Done, DoneStatus::ERROR);
    let mut more_proc = tail_done_bytes(TokenType::DoneInProc, DoneStatus::MORE);
    more_proc.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::MORE));
    let mut client = client_after_last_row(&[tail_packet(
        &[[0xff].as_slice(), &error_done].concat(),
        true,
    )])
    .await;
    assert_eq!(
        client.try_peek_past_current_row().unwrap(),
        CursorPoll::Pending
    );
    assert!(!client.current_result_set_has_been_read_till_end);

    let mut client =
        client_after_last_row(&[tail_packet(&[[0xff].as_slice(), &more_proc].concat(), true)])
            .await;
    assert_eq!(
        client.try_peek_past_current_row().unwrap(),
        CursorPoll::Ready(false)
    );
    assert_eq!(
        client.try_complete_current_result().unwrap(),
        CursorPoll::Pending
    );
    assert!(!client.complete_current_result().await.unwrap());
    assert!(client.has_open_batch());
}

/// MS-TDS 2.2.7.6-2.2.7.8: neither a DONEINPROC nor a DONE_RPCINBATCH
/// DONEPROC ends the response with MORE clear, so the buffered readers must
/// not close the batch at one and leave the final DONEPROC unread (#1220).
#[tokio::test]
async fn sync_tail_readers_keep_the_batch_open_past_dones_that_do_not_end_the_response() {
    let final_proc = tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL);

    let mut in_proc = vec![0xff];
    in_proc.extend(tail_done_bytes(TokenType::DoneInProc, DoneStatus::COUNT));
    in_proc.extend(&final_proc);
    let mut client = client_after_last_row(&[tail_packet(&in_proc, true)]).await;
    assert_eq!(
        client.try_peek_past_current_row().unwrap(),
        CursorPoll::Ready(false)
    );
    assert!(client.has_open_batch());
    assert!(client.complete_current_result().await.unwrap());

    let mut in_batch = vec![0xff];
    in_batch.extend(tail_done_bytes(TokenType::DoneInProc, DoneStatus::MORE));
    in_batch.extend(tail_done_bytes(
        TokenType::DoneProc,
        DoneStatus::RPC_IN_BATCH,
    ));
    in_batch.extend(&final_proc);
    let mut client = client_after_last_row(&[tail_packet(&in_batch, true)]).await;
    assert_eq!(
        client.try_peek_past_current_row().unwrap(),
        CursorPoll::Ready(false)
    );
    assert_eq!(
        client.try_complete_current_result().unwrap(),
        CursorPoll::Pending
    );
    assert!(!client.complete_current_result().await.unwrap());
    assert!(client.has_open_batch());
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
    assert!(!client.has_open_batch());
}

/// A parameter-array row set ends through `observe_prepared_batch_done`, which
/// closes its parameter set. The buffered row-end path must not skip it.
#[tokio::test]
async fn sync_tail_closes_a_prepared_batch_parameter_set_like_async() {
    let payload = [
        [0xff].as_slice(),
        &tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL),
    ]
    .concat();
    let mut client = client_after_last_row(&[tail_packet(&payload, true)]).await;
    client.prepared_batch = Some(Box::new(PreparedBatchReadState {
        current: Some(PreparedBatchReadState::next_row(0)),
        remaining: Vec::new().into_iter(),
        completed: Vec::new(),
        discarded: None,
    }));

    let has_row = match client.try_peek_past_current_row().unwrap() {
        CursorPoll::Ready(has_row) => has_row,
        CursorPoll::Pending => client.peek_past_current_row().await.unwrap(),
    };

    assert!(!has_row);
    let results = client.take_prepared_batch_results().unwrap();
    assert_eq!(results.rows.len(), 1, "the parameter set was never closed");
    assert!(results.complete);
}

/// The same for the RPC tail after a parameter set's DONEINPROC.
#[tokio::test]
async fn sync_rpc_tail_closes_a_prepared_batch_parameter_set_like_async() {
    let payload = [
        [0xff].as_slice(),
        &tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL),
    ]
    .concat();
    let mut client = client_after_last_row(&[tail_packet(&payload, true)]).await;
    client.current_result_set_has_been_read_till_end = true;
    client.current_result_ended_with_done_in_proc = true;
    client.prepared_batch = Some(Box::new(PreparedBatchReadState {
        current: Some(PreparedBatchReadState::next_row(0)),
        remaining: Vec::new().into_iter(),
        completed: Vec::new(),
        discarded: None,
    }));

    let batch_done = match client.try_complete_current_result().unwrap() {
        CursorPoll::Ready(done) => done,
        CursorPoll::Pending => client.complete_current_result().await.unwrap(),
    };

    assert!(batch_done);
    let results = client.take_prepared_batch_results().unwrap();
    assert_eq!(results.rows.len(), 1, "the parameter set was never closed");
    assert!(results.complete);
}

/// A client whose row set ended on DONEINPROC MORE, with a buffered RPC tail
/// (RETURNSTATUS and a final DONEPROC) that the sync path could read whole.
async fn client_before_buffered_rpc_tail() -> TdsClient {
    let mut payload = vec![0xff, TokenType::ReturnStatus as u8];
    payload.extend_from_slice(&0_i32.to_le_bytes());
    payload.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL));
    let mut client = client_after_last_row(&[tail_packet(&payload, true)]).await;
    client.current_result_set_has_been_read_till_end = true;
    client.current_result_ended_with_done_in_proc = true;
    client
}

/// A token parked by an earlier look-ahead precedes the buffered bytes, so the
/// tail behind it must not be settled first.
#[tokio::test]
async fn sync_rpc_tail_leaves_a_parked_token_to_async() {
    let mut client = client_before_buffered_rpc_tail().await;
    client.parked_token = Some(Box::new(Tokens::DoneInProc(DoneToken {
        status: DoneStatus::MORE | DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Update,
        row_count: 2,
    })));

    assert_eq!(
        client.try_complete_current_result().unwrap(),
        CursorPoll::Pending
    );
    assert!(client.parked_token.is_some());
    assert!(!client.complete_current_result().await.unwrap());
    assert!(client.has_open_batch());
    assert_eq!(client.get_return_status(), None);
}

/// A cancelled request must take the ATTENTION settlement path, even when its
/// tail is already buffered.
#[tokio::test]
async fn sync_rpc_tail_leaves_a_cancelled_request_to_async() {
    let mut client = client_before_buffered_rpc_tail().await;
    let cancellation = CancelHandle::new();
    client.cancel_handle = Some(cancellation.child_handle());
    cancellation.cancel();

    assert_eq!(
        client.try_complete_current_result().unwrap(),
        CursorPoll::Pending
    );
    assert_eq!(client.get_return_status(), None);
    assert!(client.has_open_batch());
}

/// A final DONEPROC with either error flag does not close the RPC tail as a
/// success, on the buffered or the async path: it is parked for `advance`,
/// which rejects it for want of an ERROR token. DONE_SRVERROR stands in for
/// DONE_ERROR on a severe error (MS-TDS 2.2.7.6).
#[tokio::test]
async fn rpc_tail_leaves_an_error_flagged_done_proc_to_advance() {
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        let mut payload = vec![0xff, TokenType::ReturnStatus as u8];
        payload.extend_from_slice(&0_i32.to_le_bytes());
        payload.extend(tail_done_bytes(TokenType::DoneProc, flag));
        let mut client = client_after_last_row(&[tail_packet(&payload, true)]).await;
        client.current_result_set_has_been_read_till_end = true;
        client.current_result_ended_with_done_in_proc = true;

        assert_eq!(
            client.try_complete_current_result().unwrap(),
            CursorPoll::Pending,
            "{flag:?}"
        );
        assert!(!client.complete_current_result().await.unwrap(), "{flag:?}");
        assert!(client.has_open_batch(), "{flag:?}");
        match client.advance().await {
            Err(crate::error::Error::ProtocolError(message)) => assert_eq!(
                message,
                "Server reported error in DONE token without preceding ERROR token"
            ),
            other => panic!("{flag:?}: expected a protocol error, got {other:?}"),
        }
    }
}

/// A RETURNVALUE token ([MS-TDS] 2.2.7.19) for an unencrypted output parameter.
/// `rest` is TYPE_INFO's variable part followed by the value.
fn tail_return_value_bytes(
    ordinal: u16,
    name: &str,
    data_type: TdsDataType,
    rest: &[u8],
) -> Vec<u8> {
    let name = crate::test_packet_support::encode_utf16_le(name);
    let mut bytes = vec![TokenType::ReturnValue as u8];
    bytes.extend_from_slice(&ordinal.to_le_bytes());
    bytes.push(u8::try_from(name.len() / 2).unwrap());
    bytes.extend_from_slice(&name);
    bytes.push(0x01);
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    bytes.push(data_type as u8);
    bytes.extend_from_slice(rest);
    bytes
}

fn tail_int_return_value_bytes(ordinal: u16, name: &str, value: i32) -> Vec<u8> {
    let rest = [[4, 4].as_slice(), &value.to_le_bytes()].concat();
    tail_return_value_bytes(ordinal, name, TdsDataType::IntN, &rest)
}

/// `sp_prepexec`'s tail after its row set: RETURNVALUE `@handle` = 9, two more
/// output parameters (one sent unnamed, one NULL), RETURNSTATUS 5 and the
/// final DONEPROC.
fn prepexec_tail() -> Vec<u8> {
    let mut tail = tail_int_return_value_bytes(0, "@handle", 9);
    tail.extend(tail_int_return_value_bytes(1, "", 42));
    tail.extend(tail_return_value_bytes(
        2,
        "@flag",
        TdsDataType::BitN,
        &[1, 0],
    ));
    tail.push(TokenType::ReturnStatus as u8);
    tail.extend_from_slice(&5_i32.to_le_bytes());
    tail.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL));
    tail
}

async fn client_before_rpc_tail(
    packets: &[Vec<u8>],
    pending_capture: Option<StatementId>,
) -> TdsClient {
    let mut client = client_after_last_row(packets).await;
    client.current_result_set_has_been_read_till_end = true;
    client.current_result_ended_with_done_in_proc = true;
    client.pending_capture = pending_capture;
    client.output_names_by_ordinal = vec![(1, ParameterName::Text("@named".to_owned()))];
    client
}

/// What the RPC tail leaves behind for the caller.
fn rpc_tail_outcome(client: &TdsClient) -> String {
    format!(
        "handle={:?} capture={:?} values={:?} status={:?} open={}",
        client.prepared_handle_for_test(sid(1)),
        client.pending_capture,
        client.get_return_values(),
        client.get_return_status(),
        client.has_open_batch(),
    )
}

/// The buffered tail captures the `sp_prepexec` handle and surfaces every other
/// output parameter exactly as the async look-ahead does, with and without a
/// capture armed.
#[tokio::test]
async fn sync_rpc_tail_reads_buffered_return_values_like_async() {
    let payload = [[0xff].as_slice(), &prepexec_tail()].concat();
    for capture in [Some(sid(1)), None] {
        let mut sync_client = client_before_rpc_tail(&[tail_packet(&payload, true)], capture).await;
        assert_eq!(
            sync_client.try_complete_current_result().unwrap(),
            CursorPoll::Ready(true),
            "capture {capture:?}"
        );

        let mut async_client =
            client_before_rpc_tail(&[tail_packet(&payload, true)], capture).await;
        assert!(async_client.complete_current_result().await.unwrap());

        assert_eq!(
            rpc_tail_outcome(&sync_client),
            rpc_tail_outcome(&async_client)
        );
        let values = sync_client.get_return_values();
        if capture.is_some() {
            assert_eq!(sync_client.prepared_handle_for_test(sid(1)), Some(9));
            assert_eq!(values.len(), 2);
        } else {
            assert_eq!(sync_client.prepared_handle_for_test(sid(1)), None);
            assert_eq!(values.len(), 3);
            assert!(matches!(values[0].value, ColumnValues::Int(9)));
        }
        let named = &values[values.len() - 2];
        assert_eq!(
            (named.param_ordinal, named.param_name.as_str()),
            (1, "@named")
        );
        assert!(matches!(named.value, ColumnValues::Int(42)));
        assert!(matches!(values[values.len() - 1].value, ColumnValues::Null));
        assert!(sync_client.pending_capture.is_none());
        assert_eq!(sync_client.get_return_status(), Some(5));
        assert!(!sync_client.has_open_batch());
    }
}

/// A RETURNVALUE split across packets cannot be read from the buffer: the sync
/// attempt consumes nothing, and the async path reads the whole tail.
#[tokio::test]
async fn sync_rpc_tail_with_a_split_return_value_falls_back_to_async() {
    let stream = [[0xff].as_slice(), &prepexec_tail()].concat();
    let second_value = 1 + tail_int_return_value_bytes(0, "@handle", 9).len();
    for split in [1 + 10, second_value + 3] {
        let packets = [
            tail_packet(&stream[..split], false),
            tail_packet(&stream[split..], true),
        ];
        let mut client = client_before_rpc_tail(&packets, Some(sid(1))).await;

        assert_eq!(
            client.try_complete_current_result().unwrap(),
            CursorPoll::Pending,
            "split at {split}"
        );
        assert_eq!(client.prepared_handle_for_test(sid(1)), None);
        assert!(client.get_return_values().is_empty());
        assert_eq!(client.get_return_status(), None);
        assert!(client.has_open_batch());

        assert!(client.complete_current_result().await.unwrap());
        assert_eq!(client.prepared_handle_for_test(sid(1)), Some(9));
        assert_eq!(client.get_return_values().len(), 2);
        assert_eq!(client.get_return_status(), Some(5));
    }
}

/// An output parameter of a type the buffered parser leaves to the async one
/// keeps the whole tail on the async path, including the values before it.
#[tokio::test]
async fn sync_rpc_tail_leaves_an_unbuffered_return_value_type_to_async() {
    let mut nvarchar = vec![0x40, 0x1f, 0x09, 0x04, 0xd0, 0x00, 0x34];
    nvarchar.extend_from_slice(&2_u16.to_le_bytes());
    nvarchar.extend_from_slice(&[b'x', 0]);
    let mut payload = vec![0xff];
    payload.extend(tail_int_return_value_bytes(0, "@handle", 9));
    payload.extend(tail_return_value_bytes(
        1,
        "@text",
        TdsDataType::NVarChar,
        &nvarchar,
    ));
    payload.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL));
    let mut client = client_before_rpc_tail(&[tail_packet(&payload, true)], Some(sid(1))).await;

    assert_eq!(
        client.try_complete_current_result().unwrap(),
        CursorPoll::Pending
    );
    assert_eq!(client.prepared_handle_for_test(sid(1)), None);
    assert!(client.has_open_batch());

    assert!(client.complete_current_result().await.unwrap());
    assert_eq!(client.prepared_handle_for_test(sid(1)), Some(9));
    let values = client.get_return_values();
    assert_eq!(values.len(), 1);
    assert_eq!(values[0].param_name, "@text");
}

/// With no batch open `close_query` does no I/O; `try_close_query` does the
/// same reset without a runtime, and unlike `try_abandon_query` keeps the
/// parameter-array results the caller has yet to collect.
#[tokio::test]
async fn try_close_query_resets_a_finished_request_like_close_query() {
    fn finished_client() -> TdsClient {
        let mut client = create_test_client();
        client.batch_error_mode = BatchErrorMode::Continue;
        client.interrupted_read_settled = true;
        client.last_result_row_count = Some(3);
        client.prepared_batch = Some(Box::new(PreparedBatchReadState {
            current: None,
            remaining: Vec::new().into_iter(),
            completed: Vec::new(),
            discarded: None,
        }));
        client
    }
    fn closed_state(client: &TdsClient) -> String {
        format!(
            "{:?} {} {:?} {} {}",
            client.batch_error_mode,
            client.interrupted_read_settled,
            client.last_result_row_count,
            client.prepared_batch.is_some(),
            client.has_open_batch(),
        )
    }

    let mut sync_client = finished_client();
    assert_eq!(sync_client.try_close_query(), CursorPoll::Ready(()));
    let mut async_client = finished_client();
    async_client.close_query().await.unwrap();

    assert_eq!(closed_state(&sync_client), closed_state(&async_client));
    assert_eq!(sync_client.batch_error_mode, BatchErrorMode::Abort);
    assert!(!sync_client.interrupted_read_settled);
    assert_eq!(sync_client.last_result_row_count, None);
    assert!(sync_client.prepared_batch.is_some());
}

#[test]
fn try_close_query_leaves_an_open_batch_to_close_query() {
    let mut client = create_test_client();
    client.execution_context.set_has_open_batch(true);
    client.batch_error_mode = BatchErrorMode::Continue;

    assert_eq!(client.try_close_query(), CursorPoll::Pending);
    assert!(client.has_open_batch());
    assert_eq!(client.batch_error_mode, BatchErrorMode::Continue);
}

#[tokio::test]
async fn sync_cursor_claims_cancelled_parked_rows_like_async() {
    for synchronous in [false, true] {
        let mut transport = TestTransport::new();
        transport.sync_header_available = true;
        transport.sync_columns.push_back(ColumnValues::Int(42));
        let mut client = create_test_client_with_transport(transport);
        client.current_metadata = Some(int_column_metadata(1));
        client.current_result_set_has_been_read_till_end = false;
        assert_eq!(
            client.try_peek_past_current_row().unwrap(),
            CursorPoll::Ready(true)
        );
        let cancellation = CancelHandle::new();
        client.cancel_handle = Some(cancellation.child_handle());
        cancellation.cancel();

        if synchronous {
            assert_eq!(
                client.try_next_row_cursor().unwrap(),
                CursorPoll::Ready(true)
            );
        } else {
            assert!(client.next_row_cursor().await.unwrap());
        }
        assert!(!client.row_already_positioned);
        assert_eq!(client.try_read_row_column(0).unwrap(), CursorPoll::Pending);
    }
}

/// A DONE with an error flag and no ERROR token fails validation while the
/// walk reads the response. When that DONE leaves the response unfinished (a
/// DONEINPROC, MORE or RPC_IN_BATCH; MS-TDS 2.2.7.6-2.2.7.8) the stream must
/// be dropped, or a follow-up that skips the liveness check reads the
/// abandoned DONEPROC as its own reply.
#[tokio::test]
async fn an_unexplained_error_done_mid_response_drops_the_stream_before_a_followup_send() {
    #[derive(Debug, Clone, Copy)]
    enum Read {
        Execute,
        Advance,
        Rows,
    }
    let unfinished: [(fn() -> TokenType, DoneStatus); 4] = [
        (|| TokenType::Done, DoneStatus::MORE),
        (|| TokenType::DoneInProc, DoneStatus::MORE),
        (|| TokenType::DoneInProc, DoneStatus::empty()),
        (|| TokenType::Done, DoneStatus::RPC_IN_BATCH),
    ];
    for mode in [BatchErrorMode::Abort, BatchErrorMode::Continue] {
        for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
            for (kind, status) in unfinished {
                for read in [Read::Execute, Read::Advance, Read::Rows] {
                    let case = format!("{mode:?} {flag:?} {:?} {status:?} {read:?}", kind());
                    let mut tokens = Vec::new();
                    match read {
                        Read::Execute => {}
                        Read::Advance => tokens.extend(tail_done_bytes(
                            TokenType::Done,
                            DoneStatus::MORE | DoneStatus::COUNT,
                        )),
                        Read::Rows => {
                            tokens.extend(colmetadata_single_int_bytes("a"));
                            tokens.extend(row_int_bytes(1));
                        }
                    }
                    tokens.extend(tail_done_bytes(kind(), status | flag));
                    tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()));
                    let (mut client, _peer) = transaction_client_over_live_peer(&tokens).await;

                    let failed = async {
                        client
                            .execute("q".to_string(), ExecuteOptions::new().on_error(mode))
                            .await?;
                        match read {
                            Read::Execute => {}
                            Read::Advance => {
                                client.advance().await?;
                            }
                            Read::Rows => while client.next_row().await?.is_some() {},
                        }
                        Ok::<_, crate::error::Error>(())
                    }
                    .await;
                    assert!(
                        matches!(failed, Err(crate::error::Error::ProtocolError(_))),
                        "{case}: {failed:?}"
                    );

                    let next = tokio::time::timeout(
                        Duration::from_secs(5),
                        client.save_transaction("point".into()),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("{case}: follow-up hung"));
                    // Refused as busy (the batch is still open) or failed on the
                    // dropped stream; never the abandoned DONEPROC read as success.
                    assert!(
                        matches!(
                            next,
                            Err(crate::error::Error::ConnectionClosed(_)
                                | crate::error::Error::UsageError(_))
                        ),
                        "{case}: the follow-up read the abandoned DONEPROC: {next:?}"
                    );
                }
            }
        }
    }

    // Control: a rejected DONE that ends the response leaves nothing unread, so
    // the stream stays in sync and the connection stays usable.
    for kind in [|| TokenType::Done, || TokenType::DoneProc] {
        let (mut client, _peer) =
            transaction_client_over_live_peer(&tail_done_bytes(kind(), DoneStatus::ERROR)).await;
        let failed = client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Abort),
            )
            .await;
        assert!(
            matches!(failed, Err(crate::error::Error::ProtocolError(_))),
            "{:?}: {failed:?}",
            kind()
        );
        assert!(
            !client.is_connection_dead(),
            "{:?}: a rejected terminal DONE leaves the stream in sync",
            kind()
        );
    }
}
