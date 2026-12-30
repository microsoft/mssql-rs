// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

/// Returning an error must not cost the connection its retirement. A
/// severity >= 20 error kills the session server-side, so even under
/// `Continue` it closes the batch and leaves the client known-dead —
/// otherwise a pool would hand the corpse to the next caller.
#[tokio::test]
async fn a_fatal_error_closes_the_batch_even_under_continue() {
    use crate::token::tokens::ErrorToken;

    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(ErrorToken {
            number: 50000,
            state: 1,
            severity: FATAL_ERROR_SEVERITY,
            message: "connection is doomed".to_string(),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 1,
        }),
        done_no_more(),
    ]);
    client.batch_error_mode = BatchErrorMode::Continue;

    let error = client.advance_to_result_boundary().await.unwrap_err();

    match error {
        crate::error::Error::SqlServerError { diagnostics } => {
            assert_eq!(diagnostics.errors.len(), 1, "the error is reported");
            assert_eq!(diagnostics.errors[0].number, 50000);
        }
        other => panic!("expected SqlServerError, got {other:?}"),
    }
    assert!(client.is_connection_dead());
    assert!(
        !client.has_open_batch(),
        "a fatal error ends the batch, so the caller stops"
    );
    assert!(!client.statement_error_completion_pending);
}

/// A prepared batch reports errors on the row, and does so whether or not
/// the statement produced a result set — `read_prepared_batch_result`
/// handles the no-row case and this the mid-row one. `Continue` must not
/// return it as `Err` as well, or the channel an error arrives on would
/// depend on the shape of the result. The mode is set explicitly: without it
/// this test would pass with the prepared-batch check moved after the
/// `Continue` one.
#[tokio::test]
async fn a_prepared_batch_keeps_its_errors_on_the_row_under_continue() {
    use crate::token::tokens::ErrorToken;

    let mut client = create_test_client();
    client.batch_error_mode = BatchErrorMode::Continue;
    client.prepared_batch = Some(Box::new(PreparedBatchReadState {
        current: Some(PreparedBatchReadState::next_row(0)),
        remaining: Vec::new().into_iter(),
        completed: Vec::new(),
        discarded: None,
    }));

    let outcome = client
        .handle_row_read_token(Tokens::Error(ErrorToken {
            number: 50000,
            state: 1,
            severity: 16,
            message: "boom".to_string(),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 1,
        }))
        .await
        .expect("a prepared batch reports on the row, not as Err");

    assert!(outcome.is_none(), "the error does not end the result set");
    assert!(!client.statement_error_completion_pending);
    let row = client.prepared_batch.as_ref().unwrap().current.as_ref();
    assert_eq!(
        row.map(|r| r.errors.len()),
        Some(1),
        "the error belongs on the prepared row"
    );
}

/// A DONE token carrying the `DONE_COUNT` flag (a DML row count). `more`
/// sets `DONE_MORE` so it is treated as a non-terminal result in a batch.
pub(super) fn done_count(cmd: CurrentCommand, rows: u64, more: bool) -> Tokens {
    let status = if more {
        DoneStatus::COUNT | DoneStatus::MORE
    } else {
        DoneStatus::COUNT
    };
    Tokens::Done(DoneToken {
        status,
        cur_cmd: cmd,
        row_count: rows,
    })
}

pub(super) fn info_token(number: u32, severity: u8, message: &str) -> Tokens {
    Tokens::Info(InfoToken {
        number,
        state: 1,
        severity,
        message: message.to_string(),
        server_name: "test-server".to_string(),
        proc_name: String::new(),
        line_number: 7,
    })
}

pub(super) fn empty_col_metadata() -> Tokens {
    Tokens::from(ColMetadataToken::default())
}

/// A COLMETADATA token for `n` nullable `int` columns, so tests can assert
/// the client is positioned on a real row set rather than a 0-column one.
pub(super) fn int_col_metadata(n: usize) -> Tokens {
    let columns = crate::test_client_support::int_columns(n);
    Tokens::from(ColMetadataToken {
        column_count: u16::try_from(columns.len()).unwrap_or(u16::MAX),
        columns,
        cek_table: Vec::new(),
    })
}

pub(super) fn stale_metadata() -> Arc<ColMetadataToken> {
    Arc::new(ColMetadataToken::default())
}

pub(super) fn int_column_metadata(column_count: usize) -> Arc<ColMetadataToken> {
    let columns = (0..column_count)
        .map(|index| crate::query::metadata::ColumnMetadata {
            user_type: 0,
            flags: 0,
            type_info: crate::datatypes::sqldatatypes::TypeInfo::fixed_len(
                crate::datatypes::sqldatatypes::TdsDataType::Int4,
            )
            .unwrap(),
            data_type: crate::datatypes::sqldatatypes::TdsDataType::Int4,
            column_name: format!("c{index}"),
            multi_part_name: None,
            crypto_metadata: None,
        })
        .collect();
    Arc::new(ColMetadataToken {
        column_count: u16::try_from(column_count).unwrap(),
        columns,
        cek_table: vec![],
    })
}

pub(super) fn mixed_lob_metadata(prefix_columns: usize) -> Arc<ColMetadataToken> {
    let mut columns = int_column_metadata(prefix_columns).columns.clone();
    columns.push(crate::query::metadata::ColumnMetadata {
        user_type: 0,
        flags: 0,
        type_info: crate::datatypes::sqldatatypes::TypeInfo::partial_len(
            crate::datatypes::sqldatatypes::TdsDataType::NVarChar,
            usize::from(u16::MAX),
            None,
        )
        .unwrap(),
        data_type: crate::datatypes::sqldatatypes::TdsDataType::NVarChar,
        column_name: "lob".to_string(),
        multi_part_name: None,
        crypto_metadata: None,
    });
    Arc::new(ColMetadataToken {
        column_count: u16::try_from(columns.len()).unwrap(),
        columns,
        cek_table: vec![],
    })
}

/// Like [`mixed_lob_metadata`], but with `suffix_columns` plain int
/// columns after the PLP column instead of the PLP column being last.
pub(super) fn mixed_lob_metadata_with_int_suffix(
    prefix_columns: usize,
    suffix_columns: usize,
) -> Arc<ColMetadataToken> {
    let mut columns = mixed_lob_metadata(prefix_columns).columns.clone();
    columns.extend(int_column_metadata(suffix_columns).columns.iter().cloned());
    Arc::new(ColMetadataToken {
        column_count: u16::try_from(columns.len()).unwrap(),
        columns,
        cek_table: vec![],
    })
}

pub(super) fn done_more() -> Tokens {
    Tokens::Done(DoneToken {
        status: DoneStatus::MORE,
        cur_cmd: CurrentCommand::Insert,
        row_count: 0,
    })
}

pub(super) fn done_in_proc_more() -> Tokens {
    Tokens::DoneInProc(DoneToken {
        status: DoneStatus::MORE,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    })
}

/// The `DONEINPROC` of a `SET @v = ...` under `SET NOCOUNT OFF`.
pub(super) fn done_in_proc_assignment() -> Tokens {
    Tokens::DoneInProc(DoneToken {
        status: DoneStatus::MORE | DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Select,
        row_count: 1,
    })
}

pub(super) fn done_proc_no_more() -> Tokens {
    Tokens::DoneProc(DoneToken {
        status: DoneStatus::FINAL,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    })
}

pub(super) fn done_more_with_count(row_count: u64) -> Tokens {
    Tokens::Done(DoneToken {
        status: DoneStatus::MORE | DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Insert,
        row_count,
    })
}

/// Statement-wise navigation exposes each no-row statement (PRINT /
/// RAISERROR) as its own result, matching msodbcsql, instead of collapsing
/// them the way `advance_to_rows()` does.
#[tokio::test]
async fn execute_exposes_each_norow_statement() {
    // Batch: PRINT N'one'; RAISERROR(N'two', 10, 1);
    let mut client = create_test_client_with_tokens(vec![
        info_token(0, 0, "print one"),
        done_more(),
        info_token(50000, 10, "raiserror two"),
        done_no_more(),
    ]);

    // First statement surfaces as its own no-row result.
    let r1 = client
        .execute(
            "PRINT N'one'; RAISERROR(N'two', 10, 1) WITH NOWAIT;".to_string(),
            (),
        )
        .await
        .unwrap();
    assert_eq!(
        r1,
        StatementResult::NoRows {
            rows_affected: None
        }
    );
    // Only the first statement's INFO is present when it is drained.
    let info1 = client.take_info_messages();
    assert!(
        info1.iter().any(|m| m.message == "print one"),
        "first statement's PRINT should be captured: {info1:?}"
    );
    assert!(
        !info1.iter().any(|m| m.message == "raiserror two"),
        "second statement's INFO must not leak into the first: {info1:?}"
    );

    // Second statement is a separate no-row result.
    let r2 = client.advance().await.unwrap();
    assert_eq!(
        r2,
        StatementResult::NoRows {
            rows_affected: None
        }
    );
    let info2 = client.take_info_messages();
    assert!(
        info2.iter().any(|m| m.message == "raiserror two"),
        "second statement's RAISERROR should surface on its own step: {info2:?}"
    );

    // No more statements.
    let r3 = client.advance().await.unwrap();
    assert_eq!(r3, StatementResult::End);
}

/// A single no-row statement is exposed once, then the batch ends.
#[tokio::test]
async fn execute_single_norow_then_end() {
    let mut client =
        create_test_client_with_tokens(vec![info_token(0, 0, "just a print"), done_no_more()]);

    let r1 = client
        .execute("PRINT N'just a print';".to_string(), ())
        .await
        .unwrap();
    assert_eq!(
        r1,
        StatementResult::NoRows {
            rows_affected: None
        }
    );

    let r2 = client.advance().await.unwrap();
    assert_eq!(r2, StatementResult::End);
}

/// Statement-wise navigation collapses pure no-op statements (no row count,
/// no messages — e.g. `CREATE TABLE`) but surfaces a DML statement's row
/// count, matching msodbcsql (`CREATE; INSERT; SELECT` exposes the INSERT
/// count and the SELECT, not the bare CREATE).
#[tokio::test]
async fn execute_collapses_noop_surfaces_rowcount() {
    let mut client = create_test_client_with_tokens(vec![
        done_more(),             // pure no-op (CREATE) - collapsed
        done_more_with_count(5), // DML with a row count - surfaced
        done_no_more(),          // trailing no-op - collapsed -> End
    ]);

    let r1 = client
        .execute(
            "CREATE TABLE #t(i int); INSERT INTO #t VALUES(1);".to_string(),
            (),
        )
        .await
        .unwrap();
    assert_eq!(
        r1,
        StatementResult::NoRows {
            rows_affected: Some(5)
        }
    );

    let r2 = client.advance().await.unwrap();
    assert_eq!(r2, StatementResult::End);
}

/// SQL Server compiles variable assignment as a SQLSELECT command and still
/// sets DONE_COUNT. Such a DONE must collapse into the following row set
/// rather than surface as a leading update-count result.
/// Observed token sequence for `DECLARE @out int = 1; EXEC dbo.p;`.
#[tokio::test]
async fn execute_skips_select_count_before_rowset() {
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Select, 1, true),
        int_col_metadata(1),
    ]);

    let result = client
        .execute("DECLARE @out int = 1; EXEC dbo.p;".to_string(), ())
        .await
        .unwrap();

    assert_eq!(result, StatementResult::Rows);
    assert_eq!(
        client
            .get_current_metadata()
            .map(|m| m.columns.len())
            .unwrap_or(0),
        1,
        "must be positioned on the procedure's row set"
    );
    assert_eq!(client.last_rows_affected(), -1);
    assert!(client.take_dml_result_counts().is_empty());
}

/// `DECLARE @x int = 1;` on its own must not report a phantom result.
#[tokio::test]
async fn execute_select_count_only_batch_ends_immediately() {
    let mut client =
        create_test_client_with_tokens(vec![done_count(CurrentCommand::Select, 1, false)]);

    let result = client
        .execute("DECLARE @x int = 1;".to_string(), ())
        .await
        .unwrap();

    assert_eq!(result, StatementResult::End);
    assert_eq!(client.last_rows_affected(), -1);
    assert!(client.take_dml_result_counts().is_empty());
}

/// Several assignments in a row all collapse.
#[tokio::test]
async fn execute_skips_consecutive_select_counts() {
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Select, 1, true),
        done_count(CurrentCommand::Select, 1, true),
        done_count(CurrentCommand::Select, 2, true),
        int_col_metadata(1),
    ]);

    let result = client
        .execute(
            "DECLARE @a int = 1; SET @a = 2; SELECT @a = v FROM t; SELECT * FROM t;".to_string(),
            (),
        )
        .await
        .unwrap();

    assert_eq!(result, StatementResult::Rows);
    assert_eq!(
        client
            .get_current_metadata()
            .map(|m| m.columns.len())
            .unwrap_or(0),
        1
    );
    assert_eq!(client.last_rows_affected(), -1);
}

/// AB#47535: a PRINT reached only *after* variable assignments. The
/// assignments' SQLSELECT-tagged DONE_COUNTs must collapse so the very first
/// result the caller sees is the PRINT's message-only result. Treating them
/// as update counts stops the batch on the DECLARE, so `execute` returns
/// `NoRows { rows_affected: Some(1) }` with no message and the ODBC layer
/// reports plain `SQL_SUCCESS` — the shape that hid PRINT output from
/// `mssql-python`'s `cursor.messages`.
///
/// Observed token sequence for
/// `DECLARE @msg VARCHAR(MAX); SET @msg = REPLICATE(CAST('a' AS VARCHAR(MAX)), 2047); PRINT @msg;`.
#[tokio::test]
async fn execute_surfaces_print_after_assignment_counts() {
    let printed = "a".repeat(2047);
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Select, 1, true),
        done_count(CurrentCommand::Select, 1, true),
        info_token(0, 0, &printed),
        done_no_more(),
    ]);

    let result = client
        .execute(
            "DECLARE @msg VARCHAR(MAX);\
             SET @msg = REPLICATE(CAST('a' AS VARCHAR(MAX)), 2047);\
             PRINT @msg;"
                .to_string(),
            (),
        )
        .await
        .unwrap();

    assert_eq!(
        result,
        StatementResult::NoRows {
            rows_affected: None
        }
    );
    assert_eq!(client.last_rows_affected(), -1);
    assert!(client.take_dml_result_counts().is_empty());

    let messages = client.take_info_messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].message, printed);
    assert_eq!(messages[0].number, 0);
}

/// A PRINT on its own statement surfaces as a message-only result (its DONE
/// carries no count); the following assignment's count is still suppressed.
#[tokio::test]
async fn execute_surfaces_message_but_skips_select_count() {
    let mut client = create_test_client_with_tokens(vec![
        info_token(0, 0, "hi"),
        done_more(),
        done_count(CurrentCommand::Select, 1, true),
        int_col_metadata(1),
    ]);

    let first = client
        .execute("PRINT 'hi'; DECLARE @x int = 1; SELECT 1;".to_string(), ())
        .await
        .unwrap();
    assert_eq!(
        first,
        StatementResult::NoRows {
            rows_affected: None
        }
    );
    assert_eq!(client.last_rows_affected(), -1);
    assert!(client.take_dml_result_counts().is_empty());

    let second = client.advance().await.unwrap();
    assert_eq!(second, StatementResult::Rows);
    assert_eq!(
        client
            .get_current_metadata()
            .map(|m| m.columns.len())
            .unwrap_or(0),
        1
    );
}

/// Under `Continue` a failure in the first statement comes back from
/// `execute` itself. It precedes any result boundary — the thing that
/// normally opens the batch — so the batch must be opened explicitly, or the
/// caller would stop and the next command would read this one's leftovers.
#[tokio::test]
async fn execute_under_continue_returns_the_error_and_keeps_the_batch_open() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(crate::token::tokens::ErrorToken {
            number: 50000,
            state: 1,
            severity: 16,
            message: "boom".to_string(),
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
        done_count(CurrentCommand::Select, 0, false),
    ]);

    let first = client
        .execute(
            "RAISERROR('boom', 16, 1); SELECT 1;".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await;

    match first {
        Err(crate::error::Error::SqlServerError { diagnostics }) => {
            assert_eq!(diagnostics.errors.len(), 1);
            assert_eq!(diagnostics.errors[0].message, "boom");
        }
        other => panic!("expected SqlServerError, got {other:?}"),
    }
    assert!(
        client.has_open_batch(),
        "the batch continues past the error"
    );
    assert!(!client.on_rows());
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    assert!(client.next_row().await.unwrap().is_none());
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
    assert!(!client.is_connection_dead());
}

/// One failed statement can send several ERROR tokens (with INFO between
/// them) before its DONE. Under `Continue` they come back as one `Err`
/// carrying all of them, not as one failed statement per token, and the first
/// token after them is kept for the next call.
#[tokio::test]
async fn continue_returns_every_error_of_a_statement_as_one_err() {
    use crate::token::tokens::ErrorToken;
    let error = |number: u32| {
        Tokens::Error(ErrorToken {
            number,
            state: 1,
            severity: 16,
            message: format!("error {number}"),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 1,
        })
    };
    let mut client = create_test_client_with_tokens(vec![
        error(50001),
        info_token(3621, 0, "The statement has been terminated."),
        error(50002),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::MORE,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
        int_col_metadata(1),
        done_count(CurrentCommand::Select, 0, false),
    ]);

    let first = client
        .execute(
            "q".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await;

    match first {
        Err(crate::error::Error::SqlServerError { diagnostics }) => {
            let numbers: Vec<u32> = diagnostics.errors.iter().map(|e| e.number).collect();
            assert_eq!(numbers, vec![50001, 50002]);
        }
        other => panic!("expected one SqlServerError, got {other:?}"),
    }
    assert_eq!(client.take_info_messages().len(), 1);
    assert!(client.has_open_batch());
    assert_eq!(
        client.advance().await.unwrap(),
        StatementResult::Rows,
        "the parked DONE closes the failed statement; no second Err"
    );
    assert!(client.next_row().await.unwrap().is_none());
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
}

/// The DONE completing a failed statement can carry a count as well as the
/// error flag — ERROR and COUNT are independent. That statement's outcome was
/// the `Err`, so the DONE must not surface it again as `NoRows`. The client is
/// also positioned on the failure, not on the previous row set, so the row
/// set's count is not reported while it is.
#[tokio::test]
async fn a_failed_statement_is_not_surfaced_again_by_its_counted_done() {
    let mut client = create_test_client_with_tokens(vec![
        int_col_metadata(1),
        done_count(CurrentCommand::Select, 1, true),
        Tokens::Error(error_token_with_severity(16)),
        Tokens::Done(DoneToken {
            status: DoneStatus::ERROR | DoneStatus::COUNT | DoneStatus::MORE,
            cur_cmd: CurrentCommand::Insert,
            row_count: 2,
        }),
        done_count(CurrentCommand::Update, 3, false),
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
    assert!(client.next_row().await.unwrap().is_none());
    assert_eq!(client.last_result_row_count(), Some(1));

    assert!(matches!(
        client.advance().await,
        Err(crate::error::Error::SqlServerError { .. })
    ));
    assert_eq!(
        client.last_result_row_count(),
        None,
        "positioned on the failure, not on the row set before it"
    );
    assert_eq!(
        client.advance().await.unwrap(),
        StatementResult::NoRows {
            rows_affected: Some(3)
        },
        "the next result is the UPDATE, not the failed INSERT again"
    );
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
}

/// The look-ahead that gathers one statement's ERROR tokens is fed by the
/// server, so it is bounded like the other token loops: an endless run of
/// ERRORs with no DONE retires the connection instead of growing forever.
#[tokio::test]
async fn an_endless_run_of_statement_errors_is_bounded_and_retires_connection() {
    let mut client = create_test_client_with_tokens(
        std::iter::repeat_with(|| Tokens::Error(error_token_with_severity(16)))
            .take(MAX_ERRORS_PER_FAILED_STATEMENT + 2)
            .collect(),
    );
    client.batch_error_mode = BatchErrorMode::Continue;

    let error = client.advance_to_result_boundary().await.unwrap_err();

    assert!(matches!(error, crate::error::Error::ProtocolError(_)));
    assert!(client.is_connection_dead());
    assert!(!client.has_open_batch());
}

/// A long message is a real token of its own, so the text the errors hold
/// is bounded as well as their number: a run of errors near the protocol's
/// message limit retires the connection well before the count is reached.
#[tokio::test]
async fn the_text_of_one_statements_errors_is_bounded() {
    let runaway = MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT / LONG_ERROR_MESSAGE_UNITS + 2;
    assert!(runaway < MAX_ERRORS_PER_FAILED_STATEMENT);
    let mut tokens: Vec<Tokens> = std::iter::repeat_with(|| {
        Tokens::Error(error_token_with_message_units(LONG_ERROR_MESSAGE_UNITS))
    })
    .take(runaway)
    .collect();
    tokens.push(Tokens::Done(DoneToken {
        status: DoneStatus::ERROR,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    }));
    let mut client = create_test_client_with_tokens(tokens);
    client.batch_error_mode = BatchErrorMode::Continue;

    match client.advance_to_result_boundary().await.unwrap_err() {
        crate::error::Error::ProtocolError(message) => {
            assert!(message.contains("Too much ERROR text"), "{message}");
        }
        other => panic!("expected the text bound, got {other:?}"),
    }
    assert!(client.is_connection_dead());
    assert!(!client.has_open_batch());
}

/// The bounds leave room for a real statement: the most errors allowed,
/// each with a full-length SQL Server message, fail the statement once
/// and keep the connection and the batch.
#[tokio::test]
async fn the_most_errors_a_statement_may_send_are_returned_together() {
    let mut tokens: Vec<Tokens> = std::iter::repeat_with(|| {
        Tokens::Error(error_token_with_message_units(SQL_SERVER_MESSAGE_UNITS))
    })
    .take(MAX_ERRORS_PER_FAILED_STATEMENT)
    .collect();
    tokens.push(Tokens::Done(DoneToken {
        status: DoneStatus::ERROR,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    }));
    let mut client = create_test_client_with_tokens(tokens);
    client.execution_context.set_has_open_batch(true);
    client.batch_error_mode = BatchErrorMode::Continue;

    match client.advance_to_result_boundary().await {
        Err(crate::error::Error::SqlServerError { diagnostics }) => {
            assert_eq!(diagnostics.errors.len(), MAX_ERRORS_PER_FAILED_STATEMENT);
        }
        other => panic!("expected one SqlServerError, got {other:?}"),
    }
    assert!(!client.is_connection_dead());
    assert!(client.has_open_batch());
}

/// The bound counts the errors kept, not the tokens read: one error followed
/// by many INFO messages is a valid statement, and returns one `Err` with the
/// batch still open.
#[tokio::test]
async fn info_messages_do_not_count_against_the_statement_error_bound() {
    let mut tokens = vec![Tokens::Error(error_token_with_severity(16))];
    tokens.extend(
        (0..MAX_ERRORS_PER_FAILED_STATEMENT as u32 + 1).map(|n| info_token(n, 0, "message")),
    );
    tokens.push(Tokens::Done(DoneToken {
        status: DoneStatus::ERROR,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    }));
    let mut client = create_test_client_with_tokens(tokens);
    client.batch_error_mode = BatchErrorMode::Continue;

    match client.advance_to_result_boundary().await {
        Err(crate::error::Error::SqlServerError { diagnostics }) => {
            assert_eq!(diagnostics.errors.len(), 1);
        }
        other => panic!("expected one SqlServerError, got {other:?}"),
    }
    assert!(!client.is_connection_dead());
    assert!(client.has_open_batch());
    assert_eq!(
        client.take_info_messages().len(),
        MAX_ERRORS_PER_FAILED_STATEMENT + 1
    );
    assert!(matches!(
        client.advance_to_result_boundary().await.unwrap(),
        ResultBoundaryKind::End
    ));
}

/// One error can be reflected by the failing statement's DONEINPROC and by
/// the enclosing DONEPROC. When that DONEPROC carries a count as well, it is
/// the same failed statement and is not surfaced as a result either. Its
/// flag may be DONE_SRVERROR, sent in place of DONE_ERROR (MS-TDS 2.2.7.6).
#[tokio::test]
async fn an_error_flagged_done_proc_with_a_count_is_not_surfaced_again() {
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        let mut client = create_test_client_with_tokens(vec![
            Tokens::Error(error_token_with_severity(16)),
            Tokens::DoneInProc(DoneToken {
                status: DoneStatus::ERROR | DoneStatus::MORE,
                cur_cmd: CurrentCommand::Insert,
                row_count: 0,
            }),
            Tokens::DoneProc(DoneToken {
                status: flag | DoneStatus::COUNT | DoneStatus::MORE,
                cur_cmd: CurrentCommand::Insert,
                row_count: 2,
            }),
            done_count(CurrentCommand::Update, 3, false),
        ]);
        client.batch_error_mode = BatchErrorMode::Continue;

        assert!(
            matches!(
                client.advance_to_result_boundary().await,
                Err(crate::error::Error::SqlServerError { .. })
            ),
            "{flag:?}"
        );
        assert!(
            matches!(
                client.advance_to_result_boundary().await.unwrap(),
                ResultBoundaryKind::NoRows {
                    rows_affected: Some(3)
                }
            ),
            "{flag:?}"
        );
    }
}

/// INFO is not kept in the error list, so a separate bound on tokens read
/// stops a run of INFO that never reaches a DONE.
#[tokio::test]
async fn an_endless_run_of_info_after_a_statement_error_is_bounded() {
    let mut tokens = vec![Tokens::Error(error_token_with_severity(16))];
    tokens.extend((0..100_001).map(|n| info_token(n, 0, "message")));
    let mut client = create_test_client_with_tokens(tokens);
    client.execution_context.set_has_open_batch(true);
    client.batch_error_mode = BatchErrorMode::Continue;

    let error = client.advance_to_result_boundary().await.unwrap_err();

    assert!(matches!(error, crate::error::Error::ProtocolError(_)));
    assert!(client.is_connection_dead());
    assert!(!client.has_open_batch());
}

/// A transport failure while gathering a statement's errors cannot be
/// resumed from, so it closes the batch and retires the connection — even
/// when an earlier result had opened the batch.
#[tokio::test]
async fn a_transport_failure_after_a_statement_error_closes_the_batch() {
    let mut client =
        create_test_client_with_tokens(vec![Tokens::Error(error_token_with_severity(16))]);
    client.execution_context.set_has_open_batch(true);
    client.batch_error_mode = BatchErrorMode::Continue;

    let error = client.advance_to_result_boundary().await.unwrap_err();

    assert!(matches!(error, crate::error::Error::ConnectionClosed(_)));
    assert!(!client.has_open_batch());
    assert!(client.is_connection_dead());
    assert!(!client.statement_error_completion_pending);
}

/// A statement error is returned before its DONE. Completing the statement
/// reads the rollback an XACT_ABORT error sends and the final DONE, so the
/// batch is over and the transaction has ended.
#[tokio::test]
async fn completing_a_failed_last_statement_closes_the_batch() {
    use crate::token::tokens::{EnvChangeToken, EnvChangeTokenSubType};

    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        Tokens::EnvChange(EnvChangeToken {
            sub_type: EnvChangeTokenSubType::RollbackTransaction,
            change_type: (42u64, 0u64).into(),
        }),
        done_no_more(),
    ]);
    client.execution_context.set_transaction_descriptor(42);
    let error = client
        .execute(
            "INSERT t VALUES (1/0)".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, crate::error::Error::SqlServerError { .. }));
    assert!(client.has_open_batch());

    assert!(!client.complete_failed_statement().await.unwrap());
    assert!(!client.has_open_batch());
    assert_eq!(client.execution_context.get_transaction_descriptor(), 0);
    assert!(!client.complete_failed_statement().await.unwrap());
}

/// With more statements after it, completing the failed statement stops at
/// its DONE, and the next result is reached as usual.
#[tokio::test]
async fn completing_a_failed_statement_keeps_a_batch_that_goes_on() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        done_more(),
        int_col_metadata(1),
        done_no_more(),
    ]);
    client
        .execute(
            "RAISERROR('e', 16, 1); SELECT 1".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap_err();

    assert!(client.complete_failed_statement().await.unwrap());
    assert!(client.has_open_batch());
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
}

/// The failed statement is the current result, and it has no count: the
/// previous statement's no longer applies (msodbcsql 18.07.0001 reports -1).
#[tokio::test]
async fn a_statement_error_clears_the_previous_statement_count() {
    let mut client = create_test_client_with_tokens(vec![
        done_more_with_count(2),
        Tokens::Error(error_token_with_severity(16)),
        done_more(),
        int_col_metadata(1),
        done_no_more(),
    ]);
    assert_eq!(
        client
            .execute(
                "INSERT t VALUES (1), (2); RAISERROR('e', 16, 1); SELECT 1".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap(),
        StatementResult::NoRows {
            rows_affected: Some(2)
        }
    );
    assert_eq!(client.last_rows_affected(), 2);

    assert!(client.advance().await.is_err());
    assert_eq!(client.last_rows_affected(), -1);
    assert!(client.complete_failed_statement().await.unwrap());
    assert_eq!(client.last_rows_affected(), -1);
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
}

/// A token that cannot belong to the failed statement is left for `advance`
/// with the batch open.
#[tokio::test]
async fn completing_a_failed_statement_leaves_a_result_for_advance() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        int_col_metadata(1),
        done_no_more(),
    ]);
    client
        .execute(
            "q".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap_err();

    assert!(client.complete_failed_statement().await.unwrap());
    assert!(client.has_open_batch());
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
}

/// A DONE reporting its own update count after the failed statement's
/// DONEINPROC is a result, not part of the procedure's tail, so its count
/// reaches `advance`.
#[tokio::test]
async fn completing_a_failed_statement_leaves_a_counted_done_for_advance() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        done_in_proc_more(),
        done_more_with_count(3),
        done_no_more(),
    ]);
    client
        .execute(
            "q".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap_err();

    assert!(client.complete_failed_statement().await.unwrap());
    assert_eq!(
        client.advance().await.unwrap(),
        StatementResult::NoRows {
            rows_affected: Some(3)
        }
    );
}

/// A statement inside `EXEC` or `sp_executesql` ends with DONEINPROC, and
/// the procedure's RETURNSTATUS and DONEPROC complete it too. The order is
/// SQL Server's for `EXEC('RAISERROR(''e'', 16, 1)')`, including the
/// SESSIONSTATE a recoverable session receives before DONEPROC.
#[tokio::test]
async fn completing_a_failed_statement_reads_its_procedure_tail() {
    use crate::token::tokens::SessionStateToken;

    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        done_in_proc_more(),
        return_status(-6),
        Tokens::SessionState(SessionStateToken {
            sequence_number: 1,
            status: 0,
            states: Vec::new(),
        }),
        done_proc_no_more(),
    ]);
    client
        .execute(
            "EXEC('RAISERROR(''e'', 16, 1)')".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap_err();

    assert!(!client.complete_failed_statement().await.unwrap());
    assert!(!client.has_open_batch());
}

/// The procedure tail stops before the next statement, whether that follows
/// the procedure or runs inside it.
#[tokio::test]
async fn completing_a_failed_statement_stops_before_the_next_statement() {
    let procedure_continues = Tokens::DoneProc(DoneToken {
        status: DoneStatus::MORE,
        cur_cmd: CurrentCommand::None,
        row_count: 0,
    });
    for tail in [vec![return_status(-6), procedure_continues], Vec::new()] {
        let mut tokens = vec![
            Tokens::Error(error_token_with_severity(16)),
            done_in_proc_more(),
        ];
        tokens.extend(tail);
        tokens.extend([int_col_metadata(1), done_no_more()]);
        let mut client = create_test_client_with_tokens(tokens);
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap_err();

        assert!(client.complete_failed_statement().await.unwrap());
        assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    }
}

/// Two statements failing inside one `EXEC`: completing the first leaves
/// the second's error for `advance`, and completing that one reads the
/// procedure tail and ends the batch.
#[tokio::test]
async fn completing_a_failed_statement_leaves_the_next_failure_for_advance() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        done_in_proc_more(),
        Tokens::Error(error_token_with_severity(16)),
        done_in_proc_more(),
        return_status(-6),
        done_proc_no_more(),
    ]);
    client
        .execute(
            "q".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap_err();

    assert!(client.complete_failed_statement().await.unwrap());
    assert!(matches!(
        client.advance().await,
        Err(crate::error::Error::SqlServerError { .. })
    ));
    assert!(!client.complete_failed_statement().await.unwrap());
    assert!(!client.has_open_batch());
}

/// The DONEINPROC that ends a statement failing inside a procedure.
fn failed_done_in_proc() -> Tokens {
    Tokens::DoneInProc(DoneToken {
        status: DoneStatus::MORE | DoneStatus::ERROR,
        cur_cmd: CurrentCommand::Select,
        row_count: 0,
    })
}

/// Executes `tokens` under `Continue`, positions on their first row set and
/// reads it into its error.
async fn failed_row_set_client(tokens: Vec<Tokens>) -> TdsClient {
    failed_row_set_client_over(TestTransport::with_tokens(tokens)).await
}

async fn failed_row_set_client_over(transport: TestTransport) -> TdsClient {
    let mut client = create_test_client_with_transport(transport);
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
        Err(crate::error::Error::SqlServerError { .. })
    ));
    assert!(client.has_open_batch());
    client
}

/// A row set returns its error from the DONE that ends it, so inside a
/// procedure the DONEINPROC is read already and only the procedure's tail
/// is left. The order is SQL Server's for
/// `EXEC sp_executesql N'SELECT n, 1/(2-n) FROM t'`.
#[tokio::test]
async fn completing_a_failed_row_set_reads_its_procedure_tail() {
    let mut client = failed_row_set_client(vec![
        int_col_metadata(1),
        Tokens::Error(error_token_with_severity(16)),
        failed_done_in_proc(),
        return_status(8134),
        done_proc_no_more(),
    ])
    .await;

    assert!(!client.complete_failed_statement().await.unwrap());
    assert!(!client.has_open_batch());
    assert_eq!(client.get_return_status(), Some(8134));
    assert!(!client.statement_error_completion_pending);
    assert!(!client.complete_failed_statement().await.unwrap());
}

/// One error can flag the DONEPROC that closes the procedure as well; the
/// returned error accounts for it, even when that DONEPROC carries a count,
/// as ERROR and COUNT are independent flags. A severe error flags it with
/// DONE_SRVERROR in place of DONE_ERROR (MS-TDS 2.2.7.6).
#[tokio::test]
async fn completing_a_failed_row_set_accepts_an_error_flagged_done_proc() {
    for (case, status, cur_cmd, row_count) in [
        ("uncounted", DoneStatus::ERROR, CurrentCommand::None, 0),
        (
            "counted",
            DoneStatus::ERROR | DoneStatus::COUNT,
            CurrentCommand::Insert,
            1,
        ),
        (
            "counted server error",
            DoneStatus::SERVER_ERROR | DoneStatus::COUNT,
            CurrentCommand::Insert,
            1,
        ),
    ] {
        let mut client = failed_row_set_client(vec![
            int_col_metadata(1),
            Tokens::Error(error_token_with_severity(16)),
            failed_done_in_proc(),
            return_status(-6),
            Tokens::DoneProc(DoneToken {
                status,
                cur_cmd,
                row_count,
            }),
        ])
        .await;

        assert!(
            !client.complete_failed_statement().await.expect(case),
            "{case}"
        );
        assert!(!client.has_open_batch(), "{case}");
        // DONE_SRVERROR breaks the session (SqlClient `TryProcessDone`), so
        // only that case retires the connection.
        assert_eq!(
            client.is_connection_dead(),
            status.contains(DoneStatus::SERVER_ERROR),
            "{case}"
        );
    }
}

/// The row-read path retires the connection on the DONE_SRVERROR that ends a
/// failed row set, as the token reader does; DONE_ERROR leaves it reusable.
#[tokio::test]
async fn a_server_error_done_ending_a_row_set_retires_the_connection() {
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        let client = failed_row_set_client(vec![
            int_col_metadata(1),
            Tokens::Error(error_token_with_severity(16)),
            Tokens::DoneInProc(DoneToken {
                status: DoneStatus::MORE | flag,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
            return_status(-6),
            done_proc_no_more(),
        ])
        .await;

        assert_eq!(
            client.is_connection_dead(),
            flag == DoneStatus::SERVER_ERROR,
            "{flag:?}"
        );
    }
}

/// Whatever follows the procedure, or the failed statement inside it, is
/// left for `advance`. A SELECT failing in a T-SQL procedure gets a second,
/// counted DONEINPROC before RETURNSTATUS; msodbcsql 18.07.0001 stops there
/// too and keeps the connection busy until SQLMoreResults.
#[tokio::test]
async fn completing_a_failed_row_set_leaves_the_next_statement() {
    let procedure_continues = Tokens::DoneProc(DoneToken {
        status: DoneStatus::MORE,
        cur_cmd: CurrentCommand::None,
        row_count: 0,
    });
    let counted_select = Tokens::DoneInProc(DoneToken {
        status: DoneStatus::MORE | DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Select,
        row_count: 1,
    });
    let cases = [
        (
            vec![return_status(8134), procedure_continues],
            vec![int_col_metadata(1), done_no_more()],
            StatementResult::Rows,
        ),
        (
            Vec::new(),
            vec![int_col_metadata(1), done_in_proc_more()],
            StatementResult::Rows,
        ),
        (
            Vec::new(),
            vec![counted_select, return_status(5), done_proc_no_more()],
            StatementResult::End,
        ),
    ];
    for (tail, next, expected) in cases {
        let mut tokens = vec![
            int_col_metadata(1),
            Tokens::Error(error_token_with_severity(16)),
            failed_done_in_proc(),
        ];
        tokens.extend(tail);
        tokens.extend(next);
        let mut client = failed_row_set_client(tokens).await;

        assert!(client.complete_failed_statement().await.unwrap());
        assert!(client.has_open_batch());
        assert_eq!(client.advance().await.unwrap(), expected);
    }
}

/// Outside a procedure a failed row set ends on a plain DONE, whose MORE
/// flag already tells whether the batch goes on: nothing more is read.
#[tokio::test]
async fn completing_a_failed_row_set_outside_a_procedure_reads_nothing() {
    let mut client = failed_row_set_client(vec![
        int_col_metadata(1),
        Tokens::Error(error_token_with_severity(16)),
        Tokens::Done(DoneToken {
            status: DoneStatus::MORE | DoneStatus::ERROR,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
        int_col_metadata(1),
        done_no_more(),
    ])
    .await;

    assert!(client.complete_failed_statement().await.unwrap());
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
}

/// A row set that ended cleanly on a DONEINPROC has no failed statement to
/// complete; its RPC tail is `complete_current_result`'s.
#[tokio::test]
async fn completing_after_a_clean_row_set_reads_nothing() {
    let mut client = create_test_client_with_tokens(vec![
        int_col_metadata(1),
        done_in_proc_more(),
        return_status(0),
        done_proc_no_more(),
    ]);
    client
        .execute(
            "q".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap();
    assert!(client.next_row().await.unwrap().is_none());

    assert!(client.complete_failed_statement().await.unwrap());
    assert_eq!(client.get_return_status(), None);
    assert!(client.complete_current_result().await.unwrap());
}

/// A transport failure while reading a failed row set's procedure tail
/// cannot be resumed from: it closes the batch and retires the connection.
#[tokio::test]
async fn a_transport_failure_in_a_failed_row_sets_procedure_tail_closes_the_batch() {
    let mut client = failed_row_set_client(vec![
        int_col_metadata(1),
        Tokens::Error(error_token_with_severity(16)),
        failed_done_in_proc(),
    ])
    .await;

    assert!(matches!(
        client.complete_failed_statement().await,
        Err(crate::error::Error::ConnectionClosed(_))
    ));
    assert!(!client.has_open_batch());
    assert!(client.is_connection_dead());
    assert!(!client.statement_error_completion_pending);
}

/// A later statement of the procedure can still be running when the failed
/// statement's DONEINPROC arrives. Completing it waits no longer than
/// msodbcsql's look-ahead, or what is left of the request's timeout, for the
/// procedure's tail. The wait is not charged to that timeout and interrupts
/// nothing: the batch stays open and `advance` reaches the later result.
#[tokio::test]
async fn completing_a_failed_statement_leaves_a_delayed_procedure_tail() {
    let quick = Duration::from_millis(300);
    for (budget, wait) in [
        (None, PROCEDURE_TAIL_WAIT),
        (Some(Duration::from_secs(30)), PROCEDURE_TAIL_WAIT),
        (Some(quick), quick),
    ] {
        let transport = TestTransport::with_tokens_pausing_before(
            vec![
                Tokens::Error(error_token_with_severity(16)),
                done_in_proc_more(),
                int_col_metadata(1),
                done_no_more(),
            ],
            2,
        );
        let waits = Arc::clone(&transport.response_waits);
        let budgets = Arc::clone(&transport.receive_timeouts);
        let attentions = Arc::clone(&transport.attentions);
        let mut client = create_test_client_with_transport(transport);
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap_err();
        client.remaining_request_timeout = budget;

        assert!(client.complete_failed_statement().await.unwrap());
        assert!(client.has_open_batch());
        let waited = waits.lock().unwrap().clone();
        assert!(
            matches!(waited[..], [given] if given <= wait && wait - given < Duration::from_millis(40)),
            "expected one wait of about {wait:?}, got {waited:?}"
        );
        assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
        let read_budget = *budgets.lock().unwrap().last().unwrap();
        if let Some(budget) = budget {
            assert!(
                budget - read_budget.unwrap() < Duration::from_millis(40),
                "the wait is not charged to the request"
            );
        }
        assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

/// The same look-ahead guards a failed row set's procedure tail.
#[tokio::test]
async fn completing_a_failed_row_set_leaves_a_delayed_procedure_tail() {
    let mut client = failed_row_set_client_over(TestTransport::with_tokens_pausing_before(
        vec![
            int_col_metadata(1),
            Tokens::Error(error_token_with_severity(16)),
            failed_done_in_proc(),
            int_col_metadata(1),
            done_no_more(),
        ],
        3,
    ))
    .await;

    assert!(client.complete_failed_statement().await.unwrap());
    assert!(client.has_open_batch());
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
}

/// The look-ahead covers the whole tail, not just its first token: once
/// RETURNSTATUS is read, a DONEPROC that has not arrived within what is left
/// of the same wait is left for `advance`, with the batch open.
#[tokio::test]
async fn completing_a_failed_statement_leaves_a_tail_stalled_after_its_return_status() {
    let transport = TestTransport::with_tokens_pausing_before(
        vec![
            Tokens::Error(error_token_with_severity(16)),
            done_in_proc_more(),
            return_status(5),
            done_proc_no_more(),
        ],
        3,
    );
    let waits = Arc::clone(&transport.response_waits);
    let attentions = Arc::clone(&transport.attentions);
    let mut client = create_test_client_with_transport(transport);
    client
        .execute(
            "q".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap_err();

    assert!(client.complete_failed_statement().await.unwrap());
    assert!(client.has_open_batch());
    assert_eq!(client.get_return_status(), Some(5));
    let waits = waits.lock().unwrap().clone();
    assert_eq!(waits.len(), 2);
    assert!(waits[1] <= waits[0], "one wait covers the tail: {waits:?}");
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
    assert!(!client.has_open_batch());
    assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// A cancellation ends the look-ahead the way its timeout does, whether the
/// tail is still on its way or already buffered: the error is returned with
/// the batch open and no ATTENTION sent, and the cancellation is left for
/// the caller to settle, as msodbcsql returns the error before settling it
/// (measured on 18.07.0001).
#[tokio::test]
async fn a_cancellation_ends_the_procedure_tail_wait() {
    let delayed = TestTransport::with_tokens_pausing_before(
        vec![
            Tokens::Error(error_token_with_severity(16)),
            done_in_proc_more(),
            int_col_metadata(1),
            done_no_more(),
        ],
        2,
    );
    let buffered = TestTransport::with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        done_in_proc_more(),
        return_status(-6),
        done_proc_no_more(),
    ]);
    for (case, transport) in [("delayed", delayed), ("buffered", buffered)] {
        let attentions = Arc::clone(&transport.attentions);
        let mut client = create_test_client_with_transport(transport);
        client
            .execute(
                "q".to_string(),
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .expect_err(case);
        let cancellation = CancelHandle::new();
        client.cancel_handle = Some(cancellation.child_handle());
        cancellation.cancel();

        assert!(
            client.complete_failed_statement().await.expect(case),
            "{case}"
        );
        assert!(client.has_open_batch(), "{case}");
        assert_eq!(
            attentions.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{case}"
        );
        assert!(
            matches!(
                client.advance().await,
                Err(crate::error::Error::OperationCancelledError(_))
            ),
            "{case}"
        );
    }
}

/// A cancellation that lands during the wait, as the tail arrives, ends the
/// look-ahead too: the tail is left unread rather than read under the
/// cancelled handle, which would send ATTENTION and fail the completion.
#[tokio::test]
async fn a_cancellation_during_the_procedure_tail_wait_leaves_an_arrived_tail() {
    let cancellation = CancelHandle::new();
    let mut transport = TestTransport::with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        done_in_proc_more(),
        return_status(-6),
        done_proc_no_more(),
    ]);
    transport.cancel_during_wait = Some(cancellation.cancel_token.clone());
    let attentions = Arc::clone(&transport.attentions);
    let mut client = create_test_client_with_transport(transport);
    client
        .execute(
            "q".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap_err();
    client.cancel_handle = Some(cancellation.child_handle());

    assert!(client.complete_failed_statement().await.unwrap());
    assert!(client.has_open_batch());
    assert_eq!(client.get_return_status(), None);
    assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(matches!(
        client.advance().await,
        Err(crate::error::Error::OperationCancelledError(_))
    ));
}

/// A tail token the look-ahead found whole is read without the cancel
/// handle, so a cancellation that lands during that read ends the
/// look-ahead before the next token, rather than sending ATTENTION for
/// bytes already received.
#[tokio::test]
async fn a_cancellation_during_a_procedure_tail_read_ends_the_look_ahead_after_it() {
    let cancellation = CancelHandle::new();
    let mut transport = TestTransport::with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        done_in_proc_more(),
        return_status(-6),
        done_proc_no_more(),
    ]);
    transport.cancel_on_receive_at = Some((2, cancellation.cancel_token.clone()));
    let attentions = Arc::clone(&transport.attentions);
    let mut client = create_test_client_with_transport(transport);
    client
        .execute(
            "q".to_string(),
            ExecuteOptions::new().on_error(BatchErrorMode::Continue),
        )
        .await
        .unwrap_err();
    client.cancel_handle = Some(cancellation.child_handle());

    assert!(client.complete_failed_statement().await.unwrap());
    assert!(client.has_open_batch());
    assert_eq!(client.get_return_status(), Some(-6));
    assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(matches!(
        client.advance().await,
        Err(crate::error::Error::OperationCancelledError(_))
    ));
}

/// MS-TDS 2.2.7.7-2.2.7.8: a DONEINPROC, or a DONEPROC with
/// DONE_RPCINBATCH, does not end the response even with MORE clear. The
/// drain after a surfaced statement error must read on to the real end, or
/// the next request reads the leftover DONEPROC as its own reply (#1220).
#[tokio::test]
async fn drain_after_statement_error_reads_to_the_done_that_ends_the_response() {
    #[derive(Debug, Clone, Copy)]
    enum Entry {
        Execute,
        NextRow,
        TrailingRowSet,
    }
    let row_set = || {
        let mut bytes = colmetadata_single_int_bytes("n");
        bytes.extend(row_int_bytes(7));
        bytes
    };
    // `None` is the control: the response ends at a terminal DONE.
    let unfinished = [
        Some(("DONEINPROC", DoneStatus::empty())),
        Some(("DONEPROC", DoneStatus::RPC_IN_BATCH)),
        None,
    ];
    for entry in [Entry::Execute, Entry::NextRow, Entry::TrailingRowSet] {
        for done in &unfinished {
            let shape = format!("{entry:?} {done:?}");
            let mut response = Vec::new();
            if matches!(entry, Entry::NextRow) {
                response.extend(row_set());
            }
            response.extend(error_token_bytes(1222, 16, "lock timeout"));
            let status = if matches!(entry, Entry::TrailingRowSet) {
                response.extend(done_bytes(DONE_MORE_ERROR));
                response.extend(row_set());
                DoneStatus::empty()
            } else {
                DoneStatus::ERROR
            };
            match done {
                Some((kind, flags)) => {
                    let kind = if *kind == "DONEINPROC" {
                        TokenType::DoneInProc
                    } else {
                        TokenType::DoneProc
                    };
                    response.extend(tail_done_bytes(kind, *flags | status));
                    response.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL));
                }
                None => response.extend(tail_done_bytes(TokenType::Done, status)),
            }
            let (mut client, mut peer) = transaction_client_over_live_peer(&response).await;

            let error = match entry {
                Entry::NextRow => {
                    client.execute("q".to_string(), ()).await.unwrap();
                    assert!(
                        ResultSet::next_row(&mut client).await.unwrap().is_some(),
                        "{shape}"
                    );
                    ResultSet::next_row(&mut client).await.unwrap_err()
                }
                Entry::Execute | Entry::TrailingRowSet => {
                    client.execute("q".to_string(), ()).await.unwrap_err()
                }
            };
            assert_eq!(expect_sql_error(error).errors[0].number, 1222, "{shape}");
            assert!(!client.is_connection_dead(), "{shape}");
            assert_next_request_reads_its_own_reply(&mut client, &mut peer, &shape).await;
        }
    }
}

/// Sends a request whose reply is ERROR 50001 and checks it reads that, not a
/// token the previous response left unread.
async fn assert_next_request_reads_its_own_reply(
    client: &mut TdsClient,
    peer: &mut tokio::io::DuplexStream,
    shape: &str,
) {
    let mut followup = error_token_bytes(50001, 16, "follow-up reply");
    followup.extend(done_bytes(DONE_ERROR_FINAL));
    let packet = TestPacketBuilder::new(PacketType::TabularResult)
        .append_bytes(&followup)
        .build();
    tokio::io::AsyncWriteExt::write_all(peer, &packet)
        .await
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), client.save_transaction("p".into()))
        .await
        .unwrap_or_else(|_| panic!("{shape}: follow-up hung"));
    let reply = reply.expect_err(&format!("{shape}: read a leftover token as its reply"));
    assert_eq!(expect_sql_error(reply).errors[0].number, 50001, "{shape}");
    assert!(!client.is_connection_dead(), "{shape}");
}

fn insert_done_bytes(kind: TokenType, status: DoneStatus) -> Vec<u8> {
    let mut bytes = tail_done_bytes(kind, status);
    bytes[3..5].copy_from_slice(&(CurrentCommand::Insert as u16).to_le_bytes());
    bytes[5..13].copy_from_slice(&3_u64.to_le_bytes());
    bytes
}

/// MS-TDS 2.2.7.6-2.2.7.8: navigation ends the batch only at a DONE or
/// DONEPROC that ends the response. A DONEINPROC, or a DONE_RPCINBATCH DONEPROC,
/// with MORE clear leaves the next request to read the leftover DONEPROC as
/// its own reply (#1220).
#[tokio::test]
async fn navigation_reads_to_the_done_that_ends_the_response() {
    let counted = StatementResult::NoRows {
        rows_affected: Some(3),
    };
    let row_set = |done: Vec<u8>| {
        let mut bytes = colmetadata_single_int_bytes("n");
        bytes.extend(row_int_bytes(7));
        bytes.extend(done);
        bytes
    };
    let final_proc = || tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL);
    let shapes = [
        (
            "counted DONEINPROC",
            [
                insert_done_bytes(TokenType::DoneInProc, DoneStatus::COUNT),
                final_proc(),
            ]
            .concat(),
            vec![counted.clone()],
        ),
        (
            "collapsed DONEINPROC",
            [
                tail_done_bytes(TokenType::DoneInProc, DoneStatus::empty()),
                final_proc(),
            ]
            .concat(),
            vec![],
        ),
        (
            "counted RPC_IN_BATCH DONEPROC",
            [
                insert_done_bytes(
                    TokenType::DoneProc,
                    DoneStatus::COUNT | DoneStatus::RPC_IN_BATCH,
                ),
                final_proc(),
            ]
            .concat(),
            vec![counted.clone()],
        ),
        (
            "RPC_IN_BATCH DONEPROC after the RPC-terminator look-ahead",
            [
                insert_done_bytes(TokenType::DoneInProc, DoneStatus::COUNT | DoneStatus::MORE),
                tail_done_bytes(TokenType::DoneProc, DoneStatus::RPC_IN_BATCH),
                final_proc(),
            ]
            .concat(),
            vec![counted.clone()],
        ),
        (
            "row set ending in DONEINPROC",
            [
                row_set(tail_done_bytes(TokenType::DoneInProc, DoneStatus::COUNT)),
                final_proc(),
            ]
            .concat(),
            vec![StatementResult::Rows],
        ),
        (
            "row set ending in RPC_IN_BATCH DONEPROC",
            [
                row_set(tail_done_bytes(
                    TokenType::DoneProc,
                    DoneStatus::COUNT | DoneStatus::RPC_IN_BATCH,
                )),
                final_proc(),
            ]
            .concat(),
            vec![StatementResult::Rows],
        ),
        (
            "control: counted terminal DONE",
            insert_done_bytes(TokenType::Done, DoneStatus::COUNT),
            vec![counted.clone()],
        ),
        (
            "control: row set ending in terminal DONE",
            row_set(tail_done_bytes(TokenType::Done, DoneStatus::COUNT)),
            vec![StatementResult::Rows],
        ),
    ];
    for (shape, response, expected) in shapes {
        let (mut client, mut peer) = transaction_client_over_live_peer(&response).await;

        let mut results = Vec::new();
        let mut result = client.execute("q".to_string(), ()).await.unwrap();
        while result != StatementResult::End {
            if result == StatementResult::Rows {
                while ResultSet::next_row(&mut client).await.unwrap().is_some() {}
            }
            results.push(result);
            result = tokio::time::timeout(Duration::from_secs(5), client.advance())
                .await
                .unwrap_or_else(|_| panic!("{shape}: advance hung"))
                .unwrap();
        }

        assert_eq!(results, expected, "{shape}");
        assert!(!client.has_open_batch(), "{shape}");
        assert_next_request_reads_its_own_reply(&mut client, &mut peer, shape).await;
    }
}

/// Under `Continue`, completing a failed statement stops only at a DONE or
/// DONEPROC that ends the response: a DONEINPROC with MORE clear still has
/// its procedure's DONEPROC to come, and DONE_RPCINBATCH another RPC (#1220).
#[tokio::test]
async fn completing_a_failed_statement_reads_to_the_done_that_ends_the_response() {
    #[derive(Debug, Clone, Copy)]
    enum Entry {
        Execute,
        NextRow,
    }
    let unfinished = [
        Some((TokenType::DoneInProc as u8, DoneStatus::empty())),
        Some((TokenType::DoneProc as u8, DoneStatus::RPC_IN_BATCH)),
        None,
    ];
    for entry in [Entry::Execute, Entry::NextRow] {
        for done in unfinished {
            let shape = format!("{entry:?} {done:?}");
            let mut response = Vec::new();
            if matches!(entry, Entry::NextRow) {
                response.extend(colmetadata_single_int_bytes("n"));
                response.extend(row_int_bytes(7));
            }
            response.extend(error_token_bytes(1222, 16, "lock timeout"));
            match done {
                Some((kind, flags)) => {
                    let kind = if kind == TokenType::DoneInProc as u8 {
                        TokenType::DoneInProc
                    } else {
                        TokenType::DoneProc
                    };
                    response.extend(tail_done_bytes(kind, flags | DoneStatus::ERROR));
                    response.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::FINAL));
                }
                None => response.extend(tail_done_bytes(TokenType::Done, DoneStatus::ERROR)),
            }
            let (mut client, mut peer) = transaction_client_over_live_peer(&response).await;
            let options = || ExecuteOptions::new().on_error(BatchErrorMode::Continue);

            let error = match entry {
                Entry::Execute => client
                    .execute("q".to_string(), options())
                    .await
                    .unwrap_err(),
                Entry::NextRow => {
                    client.execute("q".to_string(), options()).await.unwrap();
                    assert!(
                        ResultSet::next_row(&mut client).await.unwrap().is_some(),
                        "{shape}"
                    );
                    ResultSet::next_row(&mut client).await.unwrap_err()
                }
            };
            assert_eq!(expect_sql_error(error).errors[0].number, 1222, "{shape}");

            let more =
                tokio::time::timeout(Duration::from_secs(5), client.complete_failed_statement())
                    .await
                    .unwrap_or_else(|_| panic!("{shape}: completion hung"))
                    .unwrap();
            if more {
                let result = tokio::time::timeout(Duration::from_secs(5), client.advance())
                    .await
                    .unwrap_or_else(|_| panic!("{shape}: advance hung"))
                    .unwrap();
                assert_eq!(result, StatementResult::End, "{shape}");
            }
            assert!(!client.has_open_batch(), "{shape}");
            assert_next_request_reads_its_own_reply(&mut client, &mut peer, &shape).await;
        }
    }
}

/// SQL Server returns sp_prepexec's `@handle` after the failed statement's
/// DONEINPROC, which 2019 and 2025 flag `MORE | ERROR`; the drain must capture
/// it before the response ends, also when MORE is clear (MS-TDS 2.2.7.7).
#[tokio::test]
async fn drain_after_statement_error_captures_handle_after_done_in_proc() {
    for (in_proc_status, returns_handle) in [
        (DoneStatus::MORE | DoneStatus::ERROR, true),
        (DoneStatus::ERROR, true),
        (DoneStatus::MORE | DoneStatus::ERROR, false),
    ] {
        let shape = format!("{in_proc_status:?} returns_handle={returns_handle}");
        let mut tokens = vec![
            Tokens::Error(error_token_with_severity(16)),
            Tokens::DoneInProc(DoneToken {
                status: in_proc_status,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
        ];
        if returns_handle {
            tokens.push(Tokens::ReturnValue(ae_return_value_token(
                "@handle",
                ColumnValues::Int(9),
                None,
            )));
        }
        tokens.push(done_proc_no_more());
        let mut client = create_test_client_with_tokens(tokens);
        let mut statement = PreparedStatement::new("SELECT 1");

        let error = client
            .execute_prepared(&mut statement, Vec::new(), &mut None, ())
            .await
            .expect_err(&shape);

        let numbers: Vec<_> = expect_sql_error(error)
            .errors
            .iter()
            .map(|e| e.number)
            .collect();
        assert_eq!(numbers, [4060], "{shape}");
        let captured = statement
            .id()
            .and_then(|id| client.prepared_handles.get(&id).copied());
        assert_eq!(captured, returns_handle.then_some(9), "{shape}");
        assert!(client.pending_capture.is_none(), "{shape}");
        assert!(!client.has_open_batch(), "{shape}");
    }
}

/// A capture still pending at the end of a drain is aborted when any DONE of
/// the response failed, including an earlier DONEINPROC flagged ERROR or
/// SRVERROR (MS-TDS 2.2.7.6) with no ERROR token. Called directly: the
/// statement-error path's caller aborts the capture on `Err` itself.
#[tokio::test]
async fn drain_aborts_a_pending_capture_after_any_failed_done() {
    for (shape, status, aborted) in [
        ("DONE_ERROR", DoneStatus::ERROR, true),
        ("DONE_SRVERROR", DoneStatus::SERVER_ERROR, true),
        ("control: clean DONEINPROC", DoneStatus::empty(), false),
    ] {
        let mut client = create_test_client_with_tokens(vec![
            Tokens::DoneInProc(DoneToken {
                status,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
            done_proc_no_more(),
        ]);
        let statement = StatementId::from_raw_for_test(5);
        client.pending_capture = Some(statement);

        let errors = client.drain_stream().await.unwrap();

        assert!(errors.is_empty(), "{shape}");
        assert_eq!(
            client.pending_capture,
            (!aborted).then_some(statement),
            "{shape}"
        );
    }
}
