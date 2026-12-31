// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.


#[tokio::test]
async fn complete_current_result_parks_a_following_rowset() {
    let transport = TestTransport::with_tokens(vec![
        done_in_proc_more(),
        empty_col_metadata(),
        done_no_more(),
    ]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.current_result_set_has_been_read_till_end = false;
    client.execution_context.set_has_open_batch(true);

    assert!(!client.peek_past_current_row().await.unwrap());
    assert!(!client.complete_current_result().await.unwrap());
    assert!(client.current_result_set_has_been_read_till_end);
    assert!(client.has_open_batch());

    assert!(matches!(client.advance().await, Ok(StatementResult::Rows)));
    assert!(!client.current_result_set_has_been_read_till_end);

    client.close_query().await.unwrap();
    assert!(client.parked_token.is_none());
    assert!(!client.has_open_batch());
}

#[tokio::test]
async fn peek_past_current_row_already_exhausted_touches_nothing() {
    // Calling the peek when `next_row_cursor` would already short-circuit
    // (end of set previously observed) must stay free: the ODBC layer
    // calls this unconditionally after every fetch, so it must not cost an
    // extra wire round trip when the answer is already known. An empty
    // token queue makes any real transport read fail the test.
    let transport = TestTransport::with_tokens(vec![]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.current_result_set_has_been_read_till_end = true;

    let has_more = client.peek_past_current_row().await.unwrap();

    assert!(!has_more);
    assert!(!client.row_already_positioned);
}

#[tokio::test]
async fn next_row_cursor_returns_a_parked_row_without_reading_the_wire() {
    // Simulates the outcome of a prior `peek_past_current_row` call that
    // found another row: `active_row_read_state` already holds it and
    // `row_already_positioned` marks it unclaimed. The very next
    // `next_row_cursor` call must hand it back directly — not drain it as
    // an abandoned row and not touch the transport — so an empty token
    // queue still succeeds.
    let transport = TestTransport::with_tokens(vec![]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.current_result_set_has_been_read_till_end = false;
    client.row_already_positioned = true;
    client.active_row_read_state = ActiveRowReadState::RowPaused(Box::new(RowPauseState {
        next_column_index: 0,
        metadata: Arc::new(ColMetadataToken::default()),
        nbc_null_bitmap: None,
        decryptor: None,
    }));

    let has_row = client.next_row_cursor().await.unwrap();

    assert!(has_row);
    assert!(
        !client.row_already_positioned,
        "the parked row is claimed exactly once"
    );
    assert!(
        matches!(
            client.active_row_read_state,
            ActiveRowReadState::RowPaused(_)
        ),
        "the parked row itself must still be there for read_row_column"
    );
}

#[tokio::test]
async fn next_row_cursor_drains_an_unclaimed_parked_row_as_abandoned() {
    // If the caller moves on without ever consuming a parked row (no
    // `read_row_column` call in between), a second `next_row_cursor` call
    // must treat it like any other abandoned row: drain it and read the
    // next thing on the wire, rather than returning it a second time.
    let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
    // The drain resumes the parked row's remaining columns first; the mock
    // reports that skip completing cleanly (nothing revealed yet), so the
    // subsequent read genuinely comes from `receive_row_header` below —
    // matching the two-step shape a real skip-then-read-next-token would
    // have on the wire.
    transport
        .resume_results
        .push_back(RowReadResult::RowWritten);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.current_result_set_has_been_read_till_end = false;
    client.active_row_read_state = ActiveRowReadState::RowPaused(Box::new(RowPauseState {
        next_column_index: 0,
        metadata: Arc::new(ColMetadataToken::default()),
        nbc_null_bitmap: None,
        decryptor: None,
    }));
    // Deliberately NOT setting `row_already_positioned`: this row was
    // positioned by ordinary means (or a peek already claimed and it is
    // being abandoned unread), so the next call must drain it.

    let has_row = client.next_row_cursor().await.unwrap();

    assert!(!has_row, "the row was discarded; DONE was next on the wire");
    assert!(client.current_result_set_has_been_read_till_end);
}

#[test]
fn normalize_param_name_strips_at_and_uppercases() {
    // A single leading '@' is stripped and the name is ASCII-uppercased, so a
    // describe parameter name, an RPC parameter name, and a RETURNVALUE name
    // for the same parameter all normalize to the same key.
    assert_eq!(TdsClient::normalize_param_name("@Out"), "OUT");
    assert_eq!(TdsClient::normalize_param_name("out"), "OUT");
    assert_eq!(TdsClient::normalize_param_name("@p1"), "P1");
    // Only one leading '@' is stripped.
    assert_eq!(TdsClient::normalize_param_name("@@version"), "@VERSION");
    assert_eq!(TdsClient::normalize_param_name(""), "");
}

#[tokio::test]
async fn complete_current_result_does_not_probe_a_plain_batch() {
    let transport = TestTransport::with_tokens(vec![done_more(), empty_col_metadata()]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.execution_context.set_has_open_batch(true);

    assert!(!client.peek_past_current_row().await.unwrap());
    assert!(!client.complete_current_result().await.unwrap());
    assert!(client.parked_token.is_none());
    assert!(matches!(client.advance().await, Ok(StatementResult::Rows)));
}

#[tokio::test]
async fn complete_current_result_requires_an_exhausted_rowset() {
    let mut client = create_test_client_with_tokens(vec![done_in_proc_more()]);
    client.execution_context.set_has_open_batch(true);

    assert!(!client.complete_current_result().await.unwrap());
    assert!(client.execution_context.has_open_batch());
}

#[tokio::test]
async fn complete_current_result_disarms_recovery_when_attention_cleanup_fails() {
    let transport = TestTransport::with_tokens(vec![done_in_proc_more()]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.execution_context.set_has_open_batch(true);
    client.recovery_context.session_recovery_negotiated = true;

    assert!(!client.peek_past_current_row().await.unwrap());
    let cancellation = CancelHandle::new();
    client.cancel_handle = Some(cancellation.child_handle());
    cancellation.cancel();
    client.transport.mark_known_dead();

    assert!(matches!(
        client.complete_current_result().await,
        Err(crate::error::Error::OperationCancelledError(_))
    ));
    assert!(!client.recovery_context.session_recovery_negotiated);
    assert!(!client.has_open_batch());
}

#[tokio::test]
async fn complete_current_result_preserves_recovery_when_cancel_leaves_transport_alive() {
    let transport = TestTransport::with_tokens(vec![done_in_proc_more()]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.execution_context.set_has_open_batch(true);
    client.recovery_context.session_recovery_negotiated = true;

    assert!(!client.peek_past_current_row().await.unwrap());
    let cancellation = CancelHandle::new();
    client.cancel_handle = Some(cancellation.child_handle());
    cancellation.cancel();

    assert!(matches!(
        client.complete_current_result().await,
        Err(crate::error::Error::OperationCancelledError(_))
    ));
    assert!(client.recovery_context.session_recovery_negotiated);
    assert!(!client.is_connection_dead());
    assert!(!client.has_open_batch());
}

#[tokio::test]
async fn next_row_into_is_idempotent_after_end_without_metadata() {
    let mut client = create_test_client();
    client.current_metadata = None;
    client.current_result_set_has_been_read_till_end = true;
    let mut sink = DiscardRowWriter;

    assert!(
        !ResultSet::next_row_into(&mut client, &mut sink)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn consume_done_token_captures_all_info_tokens() {
    let mut client = create_test_client_with_tokens(vec![
        info_token(5701, 10, "Changed database context to 'master'."),
        info_token(0, 0, "hello from PRINT"),
        done_no_more(),
    ]);

    let rows_affected = client.consume_done_token().await.unwrap();

    assert_eq!(rows_affected, 0);
    assert_eq!(client.info_messages().len(), 2);
    assert_eq!(client.info_messages()[0].number, 5701);
    assert_eq!(client.info_messages()[0].class, 10);
    assert_eq!(client.info_messages()[1].message, "hello from PRINT");

    let messages = client.take_info_messages();
    assert_eq!(messages.len(), 2);
    assert!(client.info_messages().is_empty());
}

#[tokio::test]
async fn consume_done_token_takes_single_counted_done() {
    // A normal (non-distributed) engine reports the bulk-load row count in a
    // single DONE_COUNT token.
    let mut client =
        create_test_client_with_tokens(vec![done_count(CurrentCommand::Insert, 5000, false)]);

    let rows_affected = client.consume_done_token().await.unwrap();

    assert_eq!(rows_affected, 5000);
}

#[tokio::test]
async fn consume_done_token_does_not_double_count_distributed_dones() {
    // Regression for #209: a distributed engine (Fabric Warehouse) acknowledges
    // one bulk load with two DONE_COUNT tokens, each carrying the full count.
    // Summing them would report 2x; the authoritative value is the count itself.
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Insert, 5000, true),
        done_count(CurrentCommand::Insert, 5000, false),
    ]);

    let rows_affected = client.consume_done_token().await.unwrap();

    assert_eq!(rows_affected, 5000);
}

#[tokio::test]
async fn consume_done_token_ignores_uncounted_dones() {
    // A DONE without the COUNT flag carries a meaningless row_count that must
    // not contribute to the total. This uncounted token deliberately carries a
    // non-zero row_count (7) so the pre-fix summing behavior would report 3007;
    // reporting 3000 proves the has_count() guard, not an incidental zero.
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Done(DoneToken {
            status: DoneStatus::MORE,
            cur_cmd: CurrentCommand::Insert,
            row_count: 7,
        }),
        done_count(CurrentCommand::Insert, 3000, false),
    ]);

    let rows_affected = client.consume_done_token().await.unwrap();

    assert_eq!(rows_affected, 3000);
}

#[tokio::test]
async fn consume_done_token_reads_past_dones_that_do_not_end_the_response() {
    // MS-TDS 2.2.7.7-2.2.7.8: MORE clear does not end the response on a
    // DONEINPROC or a DONEPROC with DONE_RPCINBATCH; the terminal DONE's count
    // wins.
    for (kind, status) in [
        ("DONEINPROC", DoneStatus::COUNT),
        (
            "RPC_IN_BATCH DONEPROC",
            DoneStatus::COUNT | DoneStatus::RPC_IN_BATCH,
        ),
    ] {
        let unfinished = DoneToken {
            status,
            cur_cmd: CurrentCommand::Insert,
            row_count: 7,
        };
        let unfinished = if kind == "DONEINPROC" {
            Tokens::DoneInProc(unfinished)
        } else {
            Tokens::DoneProc(unfinished)
        };
        let mut client = create_test_client_with_tokens(vec![
            unfinished,
            done_count(CurrentCommand::Insert, 3000, false),
        ]);

        let rows_affected = client.consume_done_token().await.unwrap();

        assert_eq!(rows_affected, 3000, "{kind}");
    }
}

/// A severe error flags its DONE with DONE_SRVERROR in place of DONE_ERROR
/// (MS-TDS 2.2.7.6); with no ERROR token to explain it, the bulk load fails.
#[tokio::test]
async fn consume_done_token_rejects_either_error_flag_without_an_error_token() {
    let done = |status| {
        Tokens::Done(DoneToken {
            status,
            cur_cmd: CurrentCommand::Insert,
            row_count: 0,
        })
    };
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        for tokens in [vec![done(flag)], vec![done(DoneStatus::MORE), done(flag)]] {
            let mut client = create_test_client_with_tokens(tokens);

            match client.consume_done_token().await {
                Err(crate::error::Error::ProtocolError(message)) => assert_eq!(
                    message,
                    "Server reported error in DONE token without preceding ERROR token"
                ),
                other => panic!("{flag:?}: expected a protocol error, got {other:?}"),
            }
        }
    }
}

/// ROW, RETURNVALUE and RETURNSTATUS Debug output carries application values, so a token a
/// response consumer does not expect is named by variant in its error and logs.
#[tokio::test]
async fn unexpected_token_diagnostics_omit_the_token_payload() {
    use tracing::instrument::WithSubscriber;
    #[derive(Debug, Clone, Copy)]
    enum Site {
        BulkLoad,
        NextRow,
        ResultBoundary,
        Drain,
    }
    // 0x12345678 stands in for a decoded application value.
    let return_status = || Tokens::ReturnStatus(ReturnStatusToken { value: 0x1234_5678 });
    let row = || {
        Tokens::Row(crate::token::tokens::RowToken::new(vec![ColumnValues::Int(
            0x1234_5678,
        )]))
    };
    for (site, token, expected_error, expected_log) in [
        (
            Site::BulkLoad,
            return_status(),
            Some("Unexpected token while executing bulk load: ReturnStatus"),
            Some("Unexpected token during bulk load token=\"ReturnStatus\""),
        ),
        (
            Site::BulkLoad,
            Tokens::ReturnValue(ae_return_value_token(
                "@out",
                ColumnValues::Int(0x1234_5678),
                None,
            )),
            Some("Unexpected token while executing bulk load: ReturnValue"),
            Some("Unexpected token during bulk load token=\"ReturnValue\""),
        ),
        (
            Site::BulkLoad,
            row(),
            Some("Unexpected token while executing bulk load: Row"),
            Some("Unexpected token during bulk load token=\"Row\""),
        ),
        (
            Site::NextRow,
            return_status(),
            Some("Unexpected token while finding the next row: ReturnStatus"),
            None,
        ),
        (
            Site::NextRow,
            row(),
            Some("Unexpected token while finding the next row: Row"),
            None,
        ),
        (
            Site::ResultBoundary,
            row(),
            Some("Unexpected token while moving to next result boundary: Row"),
            Some("Unexpected token in advance_to_result_boundary token=\"Row\""),
        ),
        (
            Site::ResultBoundary,
            return_status(),
            None,
            Some("Received RETURNSTATUS"),
        ),
        (
            Site::Drain,
            row(),
            None,
            Some("Skipping token while draining token=\"Row\""),
        ),
        (
            Site::Drain,
            return_status(),
            None,
            Some("Draining RETURNSTATUS"),
        ),
    ] {
        let mut client = create_test_client_with_tokens(vec![token, done_no_more()]);
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("off,mssql_tds=debug")
            .without_time()
            .with_ansi(false)
            .with_writer(logs.reopen().unwrap())
            .finish();
        let error = async {
            match site {
                Site::BulkLoad => client.consume_done_token().await.err(),
                Site::NextRow => {
                    let token = client.next_response_token(&ParserContext::None(())).await;
                    client.handle_row_read_token(token.unwrap()).await.err()
                }
                Site::ResultBoundary => client.advance_to_result_boundary().await.err(),
                Site::Drain => {
                    assert!(client.drain_stream().await.unwrap().is_empty());
                    None
                }
            }
        }
        .with_subscriber(subscriber)
        .await;

        let message = match &error {
            Some(Error::UsageError(message) | Error::ProtocolError(message)) => {
                Some(message.as_str())
            }
            None => None,
            Some(other) => panic!("{site:?}: unexpected error {other:?}"),
        };
        assert_eq!(message, expected_error, "{site:?}");
        let logs = std::fs::read_to_string(logs.path()).unwrap();
        if let Some(expected_log) = expected_log {
            assert!(logs.contains(expected_log), "{site:?}: {logs}");
        }
        assert!(!logs.contains("305419896"), "{site:?}: {logs}");
    }
}

/// A bulk-load rejection on an error-flagged DONE with MORE leaves the rest of
/// the response unread, so a follow-up that skips the liveness check must find
/// the stream gone instead of reading the abandoned final DONE as its reply.
#[tokio::test]
async fn consume_done_token_rejection_drops_the_stream_before_a_followup_send() {
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Save,
        DtcAddress,
    }
    // Each leading DONE leaves the response unfinished: MORE, a DONEINPROC
    // even with MORE clear, and RPC_IN_BATCH on DONE or DONEPROC.
    let unfinished: [(fn() -> TokenType, DoneStatus); 4] = [
        (|| TokenType::Done, DoneStatus::MORE),
        (|| TokenType::DoneInProc, DoneStatus::empty()),
        (|| TokenType::Done, DoneStatus::RPC_IN_BATCH),
        (|| TokenType::DoneProc, DoneStatus::RPC_IN_BATCH),
    ];
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        for (kind, status) in unfinished {
            for next_request in [Next::Save, Next::DtcAddress] {
                let case = format!("{:?} {status:?} {flag:?} {next_request:?}", kind());
                let tokens = [
                    tail_done_bytes(kind(), status | flag),
                    tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()),
                ]
                .concat();
                let (mut client, _peer) = transaction_client_over_live_peer(&tokens).await;

                let result = client.consume_done_token().await;
                assert!(
                    matches!(result, Err(crate::error::Error::ProtocolError(_))),
                    "{case}"
                );

                let next = tokio::time::timeout(Duration::from_secs(5), async {
                    match next_request {
                        Next::Save => client.save_transaction("point".into()).await,
                        Next::DtcAddress => client.get_dtc_address().await.map(|_| ()),
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{case}: follow-up hung"));
                assert!(
                    matches!(next, Err(crate::error::Error::ConnectionClosed(_))),
                    "{case}: the follow-up read the rejected bulk load's final DONE: {next:?}"
                );
            }
        }
    }
}

/// A bulk-load response read that fails before its final DONE, on a decode
/// error, a rejected ENVCHANGE or an unexpected token, leaves the rest of the
/// response unread. The stream must be dropped even when a fatal ERROR already
/// marked the connection dead, and that ERROR stays the reported outcome.
#[tokio::test]
async fn consume_done_token_failure_drops_the_stream_before_a_followup_send() {
    use crate::token::parsers::common::test_utils::MockReader;
    use tokio::io::AsyncReadExt;
    use tracing::instrument::WithSubscriber;
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Save,
        DtcAddress,
    }
    let b_varchar = |value: &str| {
        let utf16 = MockReader::encode_utf16(value);
        [vec![(utf16.len() / 2) as u8], utf16].concat()
    };
    // ENVCHANGE type 4, packet size (MS-TDS 2.2.7.9), is a login-time change.
    let packet_size_change = |new_value: &str| {
        let body = [vec![4u8], b_varchar(new_value), b_varchar("4096")].concat();
        [
            vec![TokenType::EnvChange as u8],
            (body.len() as u16).to_le_bytes().to_vec(),
            body,
        ]
        .concat()
    };
    // A distinctive value, so a log that formats the token or its value is caught.
    const STATUS_VALUE: i32 = 735_918_264;
    let return_status = [
        vec![TokenType::ReturnStatus as u8],
        STATUS_VALUE.to_le_bytes().to_vec(),
    ]
    .concat();
    const OUTPUT_VALUE: i32 = 618_273_945;
    let return_value = tail_int_return_value_bytes(0, "@out", OUTPUT_VALUE);
    type Expected = fn(&crate::error::Error) -> bool;
    let failures: [(&str, Vec<u8>, Expected); 4] = [
        (
            "decode",
            packet_size_change("x"),
            |error| matches!(error, crate::error::Error::ProtocolError(m) if m == "Invalid new packet size"),
        ),
        (
            "side effect",
            packet_size_change("8192"),
            |error| matches!(error, crate::error::Error::ProtocolError(m) if m == "packet_size change unexpected"),
        ),
        (
            "unexpected token",
            return_status,
            |error| matches!(error, UsageError(m) if m == "Unexpected token while executing bulk load: ReturnStatus"),
        ),
        (
            "unexpected return value",
            return_value,
            |error| matches!(error, UsageError(m) if m == "Unexpected token while executing bulk load: ReturnValue"),
        ),
    ];
    // Severity 20 marks the connection dead before the read gives up.
    let mut fatal_error = error_token_bytes(4060, 20, "fatal");
    fatal_error[8] = 20;
    for (failure, bytes, expected) in &failures {
        for fatal in [false, true] {
            for next_request in [Next::Save, Next::DtcAddress] {
                let case = format!("{failure} fatal={fatal} {next_request:?}");
                let mut tokens = Vec::new();
                if fatal {
                    tokens.extend_from_slice(&fatal_error);
                }
                tokens.extend_from_slice(bytes);
                tokens.extend(tail_done_bytes(TokenType::Done, DoneStatus::empty()));
                let (mut client, mut peer) = transaction_client_over_live_peer(&tokens).await;

                let logs = tempfile::NamedTempFile::new().unwrap();
                let subscriber = tracing_subscriber::fmt()
                    .with_env_filter("off,mssql_tds=debug")
                    .without_time()
                    .with_ansi(false)
                    .with_writer(logs.reopen().unwrap())
                    .finish();
                let result =
                    tokio::time::timeout(Duration::from_secs(5), client.consume_done_token())
                        .with_subscriber(subscriber)
                        .await
                        .unwrap_or_else(|_| panic!("{case}: the failed read hung"));
                let logs = std::fs::read_to_string(logs.path()).unwrap();
                // Logs name the token kind, never the token or its value.
                assert!(
                    !logs.contains(&STATUS_VALUE.to_string())
                        && !logs.contains(&OUTPUT_VALUE.to_string())
                        && !logs.contains("ReturnStatusToken")
                        && !logs.contains("ReturnValueToken"),
                    "{case}: {logs}"
                );
                let variant = match *failure {
                    "unexpected token" => Some("ReturnStatus"),
                    "unexpected return value" => Some("ReturnValue"),
                    _ => None,
                };
                if let Some(variant) = variant {
                    assert!(
                        logs.lines().any(|line| line.contains("INFO")
                            && line.contains("Unexpected token during bulk load")
                            && line.contains(&format!("token=\"{variant}\""))),
                        "{case}: {logs}"
                    );
                }
                match &result {
                    Err(crate::error::Error::SqlServerError { diagnostics }) if fatal => {
                        assert_eq!(diagnostics.errors.len(), 1, "{case}");
                        assert_eq!(diagnostics.errors[0].number, 4060, "{case}");
                        let warning = logs
                            .lines()
                            .find(|line| line.contains(
                                "Bulk load response drain failed after server errors connection_retired=true"
                            ))
                            .unwrap_or_else(|| panic!("{case}: {logs}"));
                        assert!(warning.contains("WARN"), "{case}: {warning}");
                        if let Some(variant) = variant {
                            assert!(
                                warning.contains(&format!(
                                    "Unexpected token while executing bulk load: {variant}"
                                )),
                                "{case}: {warning}"
                            );
                        }
                    }
                    Err(error) if !fatal => assert!(expected(error), "{case}: {error:?}"),
                    other => panic!("{case}: {other:?}"),
                }
                assert!(client.is_connection_dead(), "{case}");
                let eof = tokio::time::timeout(
                    Duration::from_millis(500),
                    peer.read_to_end(&mut Vec::new()),
                )
                .await;
                assert!(
                    matches!(eof, Ok(Ok(_))),
                    "{case}: the failed read left the stream open"
                );
                assert!(
                    !client.recovery_context.session_recovery_negotiated,
                    "{case}: the desync left session recovery armed"
                );

                let next = tokio::time::timeout(Duration::from_secs(5), async {
                    match next_request {
                        Next::Save => client.save_transaction("point".into()).await,
                        Next::DtcAddress => client.get_dtc_address().await.map(|_| ()),
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{case}: follow-up hung"));
                assert!(
                    matches!(next, Err(crate::error::Error::ConnectionClosed(_))),
                    "{case}: the follow-up read the failed bulk load's final DONE: {next:?}"
                );
            }
        }
    }
}

/// A peer that goes away mid-response is a lost transport, not a desync: the
/// bulk-load drain drops the stream but leaves session recovery armed, and
/// still reports a server ERROR collected before the loss.
#[tokio::test]
async fn consume_done_token_broken_connection_keeps_recovery_armed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for server_error in [false, true] {
        let case = format!("server_error={server_error}");
        let mut tokens = Vec::new();
        if server_error {
            tokens.extend(error_token_bytes(3902, 16, "before the loss"));
        }
        let status = if server_error {
            DoneStatus::MORE | DoneStatus::ERROR
        } else {
            DoneStatus::MORE
        };
        tokens.extend(done_bytes(status.bits()));
        let (mut client, mut peer) = transaction_client_over_live_peer(&tokens).await;
        peer.shutdown().await.unwrap();

        let result = tokio::time::timeout(Duration::from_secs(5), client.consume_done_token())
            .await
            .unwrap_or_else(|_| panic!("{case}: the read after the loss hung"));
        match &result {
            Err(crate::error::Error::SqlServerError { diagnostics }) if server_error => {
                assert_eq!(diagnostics.errors.len(), 1, "{case}");
                assert_eq!(diagnostics.errors[0].number, 3902, "{case}");
            }
            Err(crate::error::Error::ConnectionClosed(_)) if !server_error => {}
            other => panic!("{case}: {other:?}"),
        }
        assert!(client.is_connection_dead(), "{case}");
        let eof = tokio::time::timeout(
            Duration::from_millis(500),
            peer.read_to_end(&mut Vec::new()),
        )
        .await;
        assert!(
            matches!(eof, Ok(Ok(_))),
            "{case}: the lost connection's stream was left open"
        );
        assert!(
            client.recovery_context.session_recovery_negotiated,
            "{case}: a lost transport disarmed session recovery"
        );
    }
}

/// A cancellation the server acknowledges leaves nothing unread, so the bulk
/// load drain keeps the connection and its recovery state; collected ERRORs
/// still outrank the cancellation.
#[tokio::test(start_paused = true)]
async fn consume_done_token_settled_cancellation_keeps_the_connection() {
    use tokio::io::AsyncWriteExt;
    use tracing::instrument::WithSubscriber;
    for server_error in [false, true] {
        let case = format!("server_error={server_error}");
        let mut first = Vec::new();
        if server_error {
            first.extend(error_token_bytes(3902, 16, "first"));
        }
        let status = if server_error {
            DoneStatus::MORE | DoneStatus::ERROR
        } else {
            DoneStatus::MORE
        };
        first.extend(done_bytes(status.bits()));
        let (mut client, mut peer) = transaction_client_over_live_peer(&first).await;
        let cancel = CancelHandle::new();
        client.cancel_handle = Some(cancel.child_handle());
        client.remaining_request_timeout = Some(Duration::from_secs(30));
        let token = cancel.cancel_token.clone();
        let attention_ack = TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&done_bytes(DoneStatus::ATTN.bits()))
            .build();
        let mut follow_up_reply = error_token_bytes(50001, 16, "follow-up");
        follow_up_reply.extend(done_bytes(DoneStatus::ERROR.bits()));
        let follow_up_reply = TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&follow_up_reply)
            .build();
        let server = tokio::spawn(async move {
            // Paused time only advances once the client is blocked on the read
            // after DONE_MORE, so every earlier token has been consumed by then.
            tokio::time::sleep(Duration::from_secs(1)).await;
            token.cancel();
            // `consume_done_token` sends nothing, so the ATTENTION is the
            // first message the peer sees.
            assert_eq!(
                crate::test_packet_support::read_tds_message(&mut peer).await,
                crate::test_packet_support::ATTENTION_PACKET
            );
            peer.write_all(&attention_ack).await.unwrap();
            assert_eq!(
                crate::test_packet_support::read_transaction_manager_request(&mut peer).await,
                crate::test_packet_support::save_transaction_request("point"),
                "the next message was not the follow-up"
            );
            peer.write_all(&follow_up_reply).await.unwrap();
            peer
        });

        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("off,mssql_tds=warn")
            .without_time()
            .with_ansi(false)
            .with_writer(logs.reopen().unwrap())
            .finish();
        let error = tokio::time::timeout(Duration::from_secs(30), client.consume_done_token())
            .with_subscriber(subscriber)
            .await
            .unwrap_or_else(|_| panic!("{case}: a settled cancellation must not hang"))
            .unwrap_err();
        let logs = std::fs::read_to_string(logs.path()).unwrap();
        if server_error {
            let diagnostics = expect_sql_error(error);
            assert_eq!(diagnostics.errors.len(), 1, "{case}");
            assert_eq!(diagnostics.errors[0].number, 3902, "{case}");
            assert!(
                logs.lines().any(|line| line.contains(
                    "Bulk load response drain failed after server errors connection_retired=false"
                )),
                "{case}: {logs}"
            );
        } else {
            assert!(
                matches!(error, crate::error::Error::OperationCancelledError(_)),
                "{case}: {error:?}"
            );
            assert!(logs.is_empty(), "{case}: {logs}");
        }
        assert!(!client.is_connection_dead(), "{case}");
        assert!(
            client.recovery_context.session_recovery_negotiated,
            "{case}: a settled cancellation disarmed session recovery"
        );

        client.cancel_handle = None;
        client.remaining_request_timeout = None;
        let next = tokio::time::timeout(
            Duration::from_secs(30),
            client.save_transaction("point".into()),
        )
        .await
        .unwrap_or_else(|_| panic!("{case}: follow-up hung"))
        .unwrap_err();
        let diagnostics = expect_sql_error(next);
        assert_eq!(
            diagnostics.errors[0].number, 50001,
            "{case}: the follow-up did not read its own reply"
        );
        tokio::time::timeout(Duration::from_secs(30), server)
            .await
            .unwrap_or_else(|_| panic!("{case}: the peer never finished"))
            .unwrap_or_else(|error| panic!("{case}: the peer failed: {error:?}"));
    }
}

/// A drain that gives up on a token it cannot decode leaves the rest of the
/// response unread. `retire_after_failed_drain` must drop the stream, not only
/// flag it dead, or a follow-up that skips the liveness check reads the
/// abandoned final DONEPROC as its own reply.
#[tokio::test]
async fn failed_statement_drain_drops_the_stream_before_a_followup_send() {
    #[derive(Debug, Clone, Copy)]
    enum Read {
        Execute,
        Rows,
    }
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Save,
        DtcAddress,
    }
    // BeginTransaction ENVCHANGE with a 1-byte body: rejected on decode.
    let undecodable = [0xE3_u8, 1, 0, 8];
    let error = error_token_bytes(50_000, 16, "statement failed");
    let row_set = [colmetadata_single_int_bytes("a"), row_int_bytes(1)].concat();
    let cases = [
        (BatchErrorMode::Abort, Read::Execute, vec![error.clone()]),
        (
            BatchErrorMode::Abort,
            Read::Rows,
            vec![row_set.clone(), error.clone()],
        ),
        (BatchErrorMode::Continue, Read::Execute, vec![error.clone()]),
        (BatchErrorMode::Continue, Read::Rows, vec![row_set, error]),
    ];
    for (mode, read, lead) in cases {
        for next_request in [Next::Save, Next::DtcAddress] {
            let case = format!("{mode:?} {read:?} {next_request:?}");
            let mut tokens = lead.concat();
            tokens.extend(undecodable);
            tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()));
            let (mut client, mut peer) = transaction_client_over_live_peer(&tokens).await;

            let failed = tokio::time::timeout(Duration::from_secs(5), async {
                let result = client
                    .execute("q".to_string(), ExecuteOptions::new().on_error(mode))
                    .await;
                if matches!(read, Read::Rows) {
                    // The failure must come from the row reader, not from
                    // `execute`, so that leg is independent of the Execute one.
                    let result = result.unwrap_or_else(|error| panic!("{case}: {error:?}"));
                    assert!(matches!(result, StatementResult::Rows), "{case}");
                    let first = client.next_row().await;
                    assert!(matches!(first, Ok(Some(_))), "{case}: {first:?}");
                    client.next_row().await?;
                } else {
                    result?;
                }
                Ok::<_, crate::error::Error>(())
            })
            .await
            .unwrap_or_else(|_| panic!("{case}: the failed read hung"));
            match (mode, &failed) {
                (
                    BatchErrorMode::Abort,
                    Err(crate::error::Error::SqlServerError { diagnostics }),
                ) => {
                    assert_eq!(diagnostics.errors[0].number, 50_000, "{case}")
                }
                (BatchErrorMode::Continue, Err(crate::error::Error::ProtocolError(m))) => {
                    assert_eq!(
                        m, "Invalid BeginTransaction ENVCHANGE token length 1 (expected 11)",
                        "{case}"
                    )
                }
                _ => panic!("{case}: {failed:?}"),
            }
            assert!(client.is_connection_dead(), "{case}: {failed:?}");
            // Both modes reach the site under test, `retire_after_failed_drain`.
            let eof = tokio::time::timeout(
                Duration::from_millis(500),
                tokio::io::AsyncReadExt::read_to_end(&mut peer, &mut Vec::new()),
            )
            .await;
            assert!(
                matches!(eof, Ok(Ok(_))),
                "{case}: the failed drain left the stream open"
            );

            let next = tokio::time::timeout(Duration::from_secs(5), async {
                match next_request {
                    Next::Save => client.save_transaction("point".into()).await,
                    Next::DtcAddress => client.get_dtc_address().await.map(|_| ()),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{case}: follow-up hung"));
            assert!(
                matches!(next, Err(crate::error::Error::ConnectionClosed(_))),
                "{case}: the follow-up read the abandoned final DONEPROC: {next:?}"
            );
        }
    }
}

/// A request carrying RESETCONNECTION that produces output without the
/// acknowledging ENVCHANGE fails on that first token, with the rest of its
/// response unread; the stream must be dropped before a follow-up send.
#[tokio::test]
async fn unacknowledged_reset_drops_the_stream_before_a_followup_send() {
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Save,
        DtcAddress,
    }
    #[derive(Debug, Clone, Copy)]
    enum Entry {
        Execute(BatchErrorMode),
        PreparedBatch,
        BulkPreamble,
        // A collected server ERROR must not replace the reset failure.
        PreparedBatchAfterError,
        BulkPreambleAfterError,
    }
    for entry in [
        Entry::Execute(BatchErrorMode::Abort),
        Entry::Execute(BatchErrorMode::Continue),
        Entry::PreparedBatch,
        Entry::BulkPreamble,
        Entry::PreparedBatchAfterError,
        Entry::BulkPreambleAfterError,
    ] {
        for next_request in [Next::Save, Next::DtcAddress] {
            let case = format!("{entry:?} {next_request:?}");
            let mut tokens = Vec::new();
            if matches!(
                entry,
                Entry::PreparedBatchAfterError | Entry::BulkPreambleAfterError
            ) {
                tokens.extend(error_token_bytes(4815, 16, "bulk preamble"));
            }
            tokens.extend(tail_done_bytes(TokenType::DoneInProc, DoneStatus::MORE));
            tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()));
            let (mut client, mut peer) = transaction_client_over_live_peer(&tokens).await;
            client.prepare_reset_connection(false);
            let statement_id = client.register_prepared_handle_for_test(42);

            let failed = tokio::time::timeout(Duration::from_secs(5), async {
                match entry {
                    Entry::Execute(mode) => client
                        .execute("q".to_string(), ExecuteOptions::new().on_error(mode))
                        .await
                        .map(|_| ()),
                    Entry::PreparedBatch | Entry::PreparedBatchAfterError => client
                        .execute_sp_execute_batch_for_test(statement_id, vec![Ok((0, Vec::new()))])
                        .await
                        .map(|_| ()),
                    Entry::BulkPreamble | Entry::BulkPreambleAfterError => client
                        .send_batch_and_consume_response("q".to_string(), None, None, None)
                        .await
                        .map(|_| ()),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{case}: the failed execute hung"));
            assert!(
                matches!(
                    failed,
                    Err(crate::error::Error::ConnectionResetNotAcknowledged)
                ),
                "{case}: {failed:?}"
            );
            assert!(client.is_connection_dead(), "{case}");
            // The reset site only drops the stream, so Abort and the readers
            // that retire only errors raised under them leave recovery as it
            // was; Continue disarms it through `abandon_failed_statement`.
            assert_eq!(
                client.recovery_context.session_recovery_negotiated,
                !matches!(entry, Entry::Execute(BatchErrorMode::Continue)),
                "{case}: session recovery after the unacknowledged reset"
            );
            // Peer EOF before the follow-up. The Abort legs pin the reset
            // site's own abort; a Continue leg pins the public outcome only,
            // because `end_walk_on_read_error` retires the connection on any
            // non-SQL error before `execute` returns.
            let eof = tokio::time::timeout(
                Duration::from_millis(500),
                tokio::io::AsyncReadExt::read_to_end(&mut peer, &mut Vec::new()),
            )
            .await;
            assert!(
                matches!(eof, Ok(Ok(_))),
                "{case}: the unacknowledged reset left the stream open"
            );

            let next = tokio::time::timeout(Duration::from_secs(5), async {
                match next_request {
                    Next::Save => client.save_transaction("point".into()).await,
                    Next::DtcAddress => client.get_dtc_address().await.map(|_| ()),
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{case}: follow-up hung"));
            assert!(
                matches!(next, Err(crate::error::Error::ConnectionClosed(_))),
                "{case}: the follow-up read the unacknowledged request's DONEPROC: {next:?}"
            );
        }
    }
}

/// A cancelled read whose ATTENTION goes unacknowledged leaves the response
/// unread. The transport must drop the stream there: in `Abort` mode nothing
/// on the client side retires it, and a follow-up that skips the liveness
/// check would read the late reply as its own. An acknowledged ATTENTION is
/// the control: the stream is in sync and the connection stays usable.
#[tokio::test(start_paused = true)]
async fn unsettled_interruption_drops_the_stream_before_a_followup_send() {
    use crate::connection::bulk_copy_state::ATTENTION_TIMEOUT_SECONDS;
    use tokio::io::AsyncWriteExt;
    #[derive(Debug, Clone, Copy)]
    enum Read {
        Execute,
        Row,
    }
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Save,
        DtcAddress,
    }
    let packet = |bytes: &[u8]| {
        TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(bytes)
            .build()
    };
    let final_done = || tail_done_bytes(TokenType::DoneProc, DoneStatus::empty());
    for read in [Read::Execute, Read::Row] {
        for acknowledged in [false, true] {
            for next_request in [Next::Save, Next::DtcAddress] {
                let case = format!("{read:?} acknowledged={acknowledged} {next_request:?}");
                let first = match read {
                    // The DONE with MORE is skipped, so `execute` blocks on its
                    // next token read.
                    Read::Execute => tail_done_bytes(TokenType::DoneInProc, DoneStatus::MORE),
                    Read::Row => [colmetadata_single_int_bytes("a"), row_int_bytes(1)].concat(),
                };
                let (mut client, mut peer) = transaction_client_over_live_peer(&first).await;
                let cancel = CancelHandle::new();
                let token = cancel.cancel_token.clone();
                let ack = packet(&done_bytes(DoneStatus::ATTN.bits()));
                let late = packet(&final_done());
                // Only the follow-up's reply carries this INFO, so a reused
                // connection that answered from a leftover token cannot pass.
                let reply =
                    packet(&[info_token_bytes(50_001, "follow-up reply"), final_done()].concat());
                // The cancel fires only once the reads before the target read
                // have succeeded, so the cancellation can come from nowhere
                // else.
                let follow_up = match next_request {
                    Next::Save => crate::test_packet_support::save_transaction_request("point"),
                    Next::DtcAddress => {
                        crate::test_packet_support::GET_DTC_ADDRESS_REQUEST.to_vec()
                    }
                };
                let (ready, armed) = tokio::sync::oneshot::channel::<()>();
                let server = tokio::spawn(async move {
                    armed.await.unwrap();
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    token.cancel();
                    // The SQL batch, then the ATTENTION as the next message.
                    crate::test_packet_support::read_tds_message(&mut peer).await;
                    assert_eq!(
                        crate::test_packet_support::read_tds_message(&mut peer).await,
                        crate::test_packet_support::ATTENTION_PACKET
                    );
                    if acknowledged {
                        peer.write_all(&ack).await.unwrap();
                        assert_eq!(
                            crate::test_packet_support::read_transaction_manager_request(&mut peer)
                                .await,
                            follow_up,
                            "the next message was not the follow-up"
                        );
                        peer.write_all(&reply).await.unwrap();
                        (peer, None)
                    } else {
                        tokio::time::sleep(Duration::from_secs(ATTENTION_TIMEOUT_SECONDS + 1))
                            .await;
                        let late_reply = peer.write_all(&late).await;
                        (peer, Some(late_reply))
                    }
                });

                let options = ExecuteOptions::new()
                    .on_error(BatchErrorMode::Abort)
                    .cancel(&cancel);
                let interrupted = tokio::time::timeout(Duration::from_secs(30), async {
                    match read {
                        Read::Execute => {
                            ready.send(()).unwrap();
                            client.execute("q".to_string(), options).await.map(|_| ())
                        }
                        Read::Row => {
                            let result = client.execute("q".to_string(), options).await;
                            assert!(
                                matches!(result, Ok(StatementResult::Rows)),
                                "{case}: {result:?}"
                            );
                            let first_row = client.next_row().await;
                            assert!(matches!(first_row, Ok(Some(_))), "{case}: {first_row:?}");
                            ready.send(()).unwrap();
                            client.next_row().await.map(|_| ())
                        }
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{case}: the interrupted read hung"));
                assert!(
                    matches!(
                        interrupted,
                        Err(crate::error::Error::OperationCancelledError(_))
                    ),
                    "{case}: {interrupted:?}"
                );
                assert_eq!(client.is_connection_dead(), !acknowledged, "{case}");
                assert!(!client.command_is_busy(), "{case}");

                let next = tokio::time::timeout(Duration::from_secs(30), async {
                    match next_request {
                        Next::Save => client.save_transaction("point".into()).await,
                        Next::DtcAddress => client.get_dtc_address().await.map(|_| ()),
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{case}: follow-up hung"));
                if acknowledged {
                    assert!(next.is_ok(), "{case}: {next:?}");
                    assert!(
                        client.info_messages().iter().any(|m| m.number == 50_001),
                        "{case}: the follow-up did not read its own reply"
                    );
                } else {
                    assert!(
                        matches!(next, Err(crate::error::Error::ConnectionClosed(_))),
                        "{case}: the follow-up read the cancelled request's late reply: {next:?}"
                    );
                }
                // Joined, not aborted, so a peer assertion fails the case: the
                // peer saw ATTENTION, and the late reply met a dropped stream.
                let (_peer, late_reply) = tokio::time::timeout(Duration::from_secs(60), server)
                    .await
                    .unwrap_or_else(|_| panic!("{case}: the peer never finished"))
                    .unwrap_or_else(|error| panic!("{case}: the peer failed: {error:?}"));
                if !acknowledged {
                    assert!(
                        matches!(&late_reply, Some(Err(e)) if e.kind() == std::io::ErrorKind::BrokenPipe),
                        "{case}: the late reply reached a live stream: {late_reply:?}"
                    );
                }
            }
        }
    }
}

/// A DONE with DONE_SRVERROR breaks the session even after a non-fatal ERROR
/// explained it (MS-TDS 2.2.7.6; SqlClient `TdsParser.TryProcessDone` adds a
/// fatal-class error for it), so every reader retires the connection. The
/// same tokens with DONE_ERROR leave it reusable.
#[tokio::test]
async fn a_server_error_done_retires_the_connection_on_every_read_path() {
    use crate::connection::transport::network_transport::AttentionSettlement;

    let done = |status| {
        Tokens::Done(DoneToken {
            status,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        })
    };
    let error = || Tokens::Error(error_token_with_severity(16));
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        let fatal = flag == DoneStatus::SERVER_ERROR;

        let mut client = create_test_client_with_tokens(vec![error(), done(flag)]);
        assert!(matches!(
            client.advance_to_result_boundary().await,
            Err(crate::error::Error::SqlServerError { .. })
        ));
        assert_eq!(client.is_connection_dead(), fatal, "token read, {flag:?}");

        let mut client = create_test_client_with_tokens(vec![
            error(),
            done(DoneStatus::MORE | DoneStatus::ERROR),
            int_col_metadata(1),
            done(flag),
        ]);
        assert!(matches!(
            client.advance_to_result_boundary().await,
            Err(crate::error::Error::SqlServerError { .. })
        ));
        assert_eq!(
            client.is_connection_dead(),
            fatal,
            "row-set drain, {flag:?}"
        );

        let mut client = create_test_client();
        assert!(client.apply_attention_settlement(AttentionSettlement {
            tokens: vec![done(DoneStatus::ATTN | (flag & DoneStatus::SERVER_ERROR))],
            overflowed: false,
        }));
        assert_eq!(client.is_connection_dead(), fatal, "attention, {flag:?}");
    }
}

/// A single-INT-column row used to drive the streaming bulk-load path.
struct IntRow(i32);

#[async_trait]
impl BulkLoadRow for IntRow {
    async fn write_to_packet(
        &self,
        writer: &mut StreamingBulkLoadWriter<'_>,
        column_index: &mut usize,
    ) -> TdsResult<()> {
        use crate::datatypes::column_values::ColumnValues;
        writer
            .write_column_value(*column_index, &ColumnValues::Int(self.0))
            .await?;
        *column_index += 1;
        Ok(())
    }
}

#[tokio::test]
async fn bulk_load_reports_client_rows_not_server_done_count() {
    // Regression for #209: the count reported to callers must be the number
    // of rows the client streamed to the wire — matching
    // `SqlBulkCopy.RowsCopied` and ODBC bcp (`llRowsCopiedInLastBCP`), both
    // of which count outgoing rows client-side — and must never be derived
    // from the server's DONE_COUNT. Distributed engines (Fabric Warehouse,
    // EngineEdition 11) acknowledge one bulk load with more than one
    // DONE_COUNT token, so trusting the server count double-counted.
    //
    // The mock server here returns a deliberately wrong count (999) in each
    // DONE_COUNT token; the client wrote 3 rows and must report exactly 3,
    // which is only possible if the reported value is the client-side count.
    use crate::datatypes::bulk_copy_metadata::{SqlDbType, TypeLength};
    use crate::datatypes::sqldatatypes::TdsDataType;

    let mut client = create_test_client_with_tokens(vec![
        // STEP 2: response to the INSERT BULK preamble command.
        done_no_more(),
        // STEP 5: distributed bulk-load acknowledgement — two DONE_COUNT
        // tokens, each carrying a bogus (non-client) count.
        done_count(CurrentCommand::Insert, 999, true),
        done_count(CurrentCommand::BulkInsert, 999, false),
    ]);

    let column_metadata = vec![
        BulkCopyColumnMetadata::new("id", SqlDbType::Int, TdsDataType::Int4 as u8)
            .with_length(4, TypeLength::Fixed(4)),
    ];

    let rows = vec![IntRow(10), IntRow(20), IntRow(30)];

    let reported = client
        .execute_bulk_load_streaming_zerocopy(
            "#t".to_string(),
            column_metadata,
            BulkCopyOptions::default(),
            None,
            None,
            None,
            rows.into_iter(),
            &[],
        )
        .await
        .expect("bulk load should succeed against the mock transport");

    assert_eq!(
        reported, 3,
        "must report the 3 client-written rows, not the server DONE_COUNT (999)"
    );
}

#[tokio::test(start_paused = true)]
async fn bulk_load_write_deadlines_retire_partial_metadata_rows_and_final_packets() {
    use crate::datatypes::bulk_copy_metadata::{SqlDbType, TypeLength};
    use crate::datatypes::sqldatatypes::TdsDataType;

    for (phase, lookahead_ms) in [
        ("metadata", 800),
        ("rows", 800),
        ("finalize", 800),
        ("finalize", 0),
    ] {
        let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
        transport.close_should_hang = true;
        transport
            .send_should_hang
            .store(true, std::sync::atomic::Ordering::SeqCst);
        transport.send_prefix_before_hang = true;
        transport.stall_packet_type = Some(PacketType::BulkLoad);
        let sent = Arc::clone(&transport.sent);
        let attentions = Arc::clone(&transport.attentions);
        let closes = Arc::clone(&transport.close_calls);
        let mut client = create_test_client_with_transport(transport);
        client.recovery_context.session_recovery_negotiated = true;
        let columns = (0..if phase == "metadata" { 512 } else { 1 })
            .map(|index| {
                BulkCopyColumnMetadata::new(
                    format!("c{index}"),
                    SqlDbType::Int,
                    TdsDataType::Int4 as u8,
                )
                .with_length(4, TypeLength::Fixed(4))
            })
            .collect();
        let row_count = match phase {
            "metadata" => 0,
            "rows" => 2000,
            "finalize" => 1,
            _ => unreachable!(),
        };
        let deadline = (lookahead_ms != 0)
            .then(|| (tokio::time::Instant::now() + Duration::from_secs(1)).into_std());
        tokio::time::advance(Duration::from_millis(lookahead_ms)).await;
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.execute_bulk_load_streaming_zerocopy(
                "#stalled_bulk".to_string(),
                columns,
                BulkCopyOptions::default(),
                Some(1),
                deadline,
                None,
                (0..row_count).map(IntRow),
                &[],
            ),
        )
        .await
        .expect("the bulk write deadline must beat the watchdog");
        assert!(
            matches!(result, Err(crate::error::Error::TimeoutError(_))),
            "{phase}"
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_millis(1000 - lookahead_ms),
            "{phase}",
        );
        assert!(client.is_connection_dead(), "{phase}");
        assert_eq!(
            attentions.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{phase}"
        );
        assert_eq!(
            closes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{phase}"
        );
        let length_before_retry = {
            let wire = sent.lock().unwrap();
            let mut offset = 0;
            while wire[offset] != PacketType::BulkLoad as u8 {
                offset += usize::from(u16::from_be_bytes([wire[offset + 2], wire[offset + 3]]));
            }
            assert_eq!(
                wire.len() - offset,
                8,
                "{phase}: only the bulk header was written"
            );
            wire.len()
        };
        let retry = tokio::time::timeout(
            Duration::from_secs(2),
            client.execute(
                "SELECT 1".to_string(),
                ExecuteOptions::new().timeout_secs(1),
            ),
        )
        .await;
        assert!(
            matches!(&retry, Ok(Err(crate::error::Error::ConnectionClosed(_)))),
            "{phase}: an interrupted bulk write must not enter recovery: {retry:?}"
        );
        assert!(!client.is_session_recovery_enabled(), "{phase}");
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(sent.lock().unwrap().len(), length_before_retry, "{phase}");
    }
}

#[tokio::test]
async fn bulk_load_source_error_aborts_before_finish_without_resuming_source() {
    use crate::datatypes::bulk_copy_metadata::{SqlDbType, TypeLength};
    use crate::datatypes::sqldatatypes::TdsDataType;

    let transport = TestTransport::with_tokens(vec![done_no_more(), done_no_more()]);
    let attentions = Arc::clone(&transport.attentions);
    let mut client = create_test_client_with_transport(transport);
    let columns = vec![
        BulkCopyColumnMetadata::new("id", SqlDbType::Int, TdsDataType::Int4 as u8)
            .with_length(4, TypeLength::Fixed(4)),
    ];
    let mut calls = 0;
    let rows = std::iter::from_fn(|| {
        calls += 1;
        match calls {
            1 => Some(Ok(IntRow(1))),
            2 => Some(Err(UsageError("source failed".into()))),
            _ => panic!("source resumed after failure"),
        }
    });
    let error = client
        .try_execute_bulk_load_streaming_zerocopy(
            "#source_error".into(),
            columns,
            BulkCopyOptions::default(),
            Some(1),
            None,
            None,
            rows,
            &[],
        )
        .await
        .unwrap_err();
    assert!(matches!(error, UsageError(message) if message == "source failed"));
    assert_eq!(calls, 2);
    assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!client.is_connection_dead());
    client.execute("SELECT 1".to_string(), ()).await.unwrap();
}

#[tokio::test]
async fn bulk_load_row_error_at_clean_packet_boundary_preserves_reuse() {
    use crate::datatypes::bulk_copy_metadata::{SqlDbType, TypeLength};
    use crate::datatypes::sqldatatypes::TdsDataType;

    let transport = TestTransport::with_tokens(vec![done_no_more(), done_no_more()]);
    let attentions = Arc::clone(&transport.attentions);
    let closes = Arc::clone(&transport.close_calls);
    let mut client = create_test_client_with_transport(transport);
    let columns = ["a", "b"]
        .into_iter()
        .map(|name| {
            BulkCopyColumnMetadata::new(name, SqlDbType::Int, TdsDataType::Int4 as u8)
                .with_length(4, TypeLength::Fixed(4))
        })
        .collect();
    let error = client
        .execute_bulk_load_streaming_zerocopy(
            "#invalid_bulk_row".to_string(),
            columns,
            BulkCopyOptions::default(),
            Some(1),
            None,
            None,
            [IntRow(1)].into_iter(),
            &[],
        )
        .await
        .unwrap_err();

    assert!(
        matches!(&error, UsageError(message) if message.contains("Row 1 wrote 1 columns")),
        "{error}"
    );
    assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(!client.is_connection_dead());
    client.execute("SELECT 1".to_string(), ()).await.unwrap();
}

#[test]
fn begin_command_clears_stale_info_messages() {
    // Simulates login/connect messages left on the client before a new
    // command starts. `begin_command` (called at the top of every execute*
    // entry point) must clear them so `info_messages()` reflects only the
    // current command.
    let mut client = create_test_client();
    client.extend_info_messages(vec![SqlInfoMessage::from(
        &crate::token::tokens::InfoToken {
            number: 5701,
            state: 1,
            severity: 10,
            message: "Changed database context to 'master'.".to_string(),
            server_name: "srv".to_string(),
            proc_name: String::new(),
            line_number: 1,
        },
    )]);
    assert_eq!(client.info_messages().len(), 1);

    client.begin_command();
    assert!(
        client.info_messages().is_empty(),
        "begin_command must clear stale info messages"
    );
}

#[test]
fn secondary_client_context_targets_the_current_database_without_retry() {
    let mut client_context = ClientContext::with_data_source("tcp:localhost,1433");
    client_context.database = "login_db".to_string();
    client_context.user_name = "app_login".to_string();
    client_context.connect_retry_count = 3;
    let mut client = TdsClient::new(
        AnyTransport::dynamic(TestTransport::new()),
        crate::handler::handler_factory::create_test_negotiated_settings_internal(),
        crate::connection::execution_context::ExecutionContext::new(),
        client_context,
        Vec::new(),
    );
    client.negotiated_settings.database = "current_db".to_string();

    let context = client
        .secondary_client_context()
        .expect("the login context is retained");

    assert_eq!(context.database, "current_db");
    assert_eq!(context.connect_retry_count, 0);
    assert_eq!(context.user_name, "app_login");
    assert_eq!(context.data_source, "tcp:localhost,1433");
}

#[test]
fn a_secondary_login_keeps_the_sessions_client_connection_id() {
    use crate::handler::handler_factory::create_test_negotiated_settings_internal;
    use crate::trace_context::ConnectionTrace;

    let trace = Arc::new(ConnectionTrace::default());
    let mut client_context = ClientContext::with_data_source("tcp:localhost,1433");
    client_context.set_connection_trace(Arc::clone(&trace));
    let session_id = uuid::Uuid::new_v4();
    let mut settings = create_test_negotiated_settings_internal();
    settings.client_connection_id = session_id;
    let client = TdsClient::new(
        AnyTransport::dynamic(TestTransport::new()),
        settings,
        crate::connection::execution_context::ExecutionContext::new(),
        client_context,
        Vec::new(),
    );

    let secondary_context = client
        .secondary_client_context()
        .expect("the login context is retained");
    assert!(secondary_context.connection_trace.is_none());
    let mut secondary_settings = create_test_negotiated_settings_internal();
    secondary_settings.client_connection_id = uuid::Uuid::new_v4();
    let _secondary = TdsClient::new(
        AnyTransport::dynamic(TestTransport::new()),
        secondary_settings,
        crate::connection::execution_context::ExecutionContext::new(),
        secondary_context,
        Vec::new(),
    );

    assert_eq!(trace.client_connection_id(), Some(session_id));
}

#[tokio::test]
async fn execute_sp_unprepare_clears_stale_info_messages() {
    // Regression: token-consuming commands beyond the execute*/query family
    // (here sp_unprepare, which drains via drain_stream) must also reset the
    // info buffer so a prior command's messages don't leak into this one.
    let mut client = create_test_client_with_tokens(vec![
        info_token(0, 0, "unprepare info"),
        done_no_more(),
    ]);

    // Stale message left over from an earlier command / login.
    client.extend_info_messages(vec![SqlInfoMessage {
        message: "stale from previous command".to_string(),
        state: 1,
        class: 10,
        number: 5701,
        server_name: None,
        proc_name: None,
        line_number: None,
        ..Default::default()
    }]);

    let statement_id = client.register_prepared_handle_for_test(1);
    client
        .execute_sp_unprepare_for_test(statement_id, ())
        .await
        .unwrap();

    let msgs = client.info_messages();
    assert!(
        msgs.iter()
            .all(|m| m.message != "stale from previous command"),
        "stale info from a prior command must be cleared: {msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| m.message == "unprepare info"),
        "the current command's info should be captured: {msgs:?}"
    );
}

// ── finalize_return_value (encrypted RETURNVALUE decryption) tests ──

/// Builds a minimal `CryptoMetadata` describing an encrypted `int` output
/// parameter (AEAD cipher, base type `IntN`).
fn ae_crypto_metadata() -> crate::query::metadata::CryptoMetadata {
    use crate::datatypes::sqldatatypes::{
        FixedLengthTypes, TdsDataType, TypeInfo, TypeInfoVariant,
    };
    crate::query::metadata::CryptoMetadata {
        cek_table_ordinal: 0,
        base_data_type: TdsDataType::IntN,
        base_type_info: TypeInfo {
            tds_type: TdsDataType::IntN,
            length: 4,
            type_info_variant: TypeInfoVariant::FixedLen(FixedLengthTypes::Int4),
        },
        cipher_algorithm_id: 2,
        cipher_algorithm_name: None,
        encryption_type: 1,
        normalization_rule_version: 1,
    }
}

/// Builds a RETURNVALUE token named `name` carrying `value`, with the given
/// optional crypto metadata (present = encrypted output parameter).
fn ae_return_value_token(
    name: &str,
    value: ColumnValues,
    crypto: Option<crate::query::metadata::CryptoMetadata>,
) -> crate::token::tokens::ReturnValueToken {
    use crate::datatypes::sqldatatypes::{
        FixedLengthTypes, TdsDataType, TypeInfo, TypeInfoVariant,
    };
    let column_metadata = crate::query::metadata::ColumnMetadata {
        user_type: 0,
        flags: if crypto.is_some() { 0x0800 } else { 0 },
        data_type: TdsDataType::BigVarBinary,
        type_info: TypeInfo {
            tds_type: TdsDataType::BigVarBinary,
            length: 8000,
            type_info_variant: TypeInfoVariant::FixedLen(FixedLengthTypes::Int4),
        },
        column_name: name.to_string(),
        multi_part_name: None,
        crypto_metadata: crypto,
    };
    crate::token::tokens::ReturnValueToken {
        param_ordinal: 0,
        param_name: name.to_string(),
        value,
        column_metadata: Box::new(column_metadata),
        status: crate::token::tokenitems::ReturnValueStatus::from(0u8),
    }
}

fn insert_test_cek(client: &mut TdsClient, name: &str, cek: Vec<u8>) {
    client.output_param_ceks.insert(
        TdsClient::normalize_param_name(name),
        std::sync::Arc::new(zeroize::Zeroizing::new(cek)),
    );
}

#[test]
fn finalize_return_value_passes_through_plaintext() {
    // No crypto metadata => a plaintext RETURNVALUE is returned unchanged.
    let client = create_test_client();
    let token = ae_return_value_token("@out", ColumnValues::Int(7), None);
    let rv = client.finalize_return_value(token).unwrap();
    assert_eq!(rv.value, ColumnValues::Int(7));
}

#[test]
fn finalize_return_value_passes_through_ciphertext_when_disabled() {
    // Encrypted value but the command disabled AE => ciphertext is passed
    // through unchanged and no CEK is consulted.
    let mut client = create_test_client();
    client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Disabled;
    let token = ae_return_value_token(
        "@out",
        ColumnValues::Bytes(vec![1, 2, 3]),
        Some(ae_crypto_metadata()),
    );
    let rv = client.finalize_return_value(token).unwrap();
    assert_eq!(rv.value, ColumnValues::Bytes(vec![1, 2, 3]));
}

#[test]
fn finalize_return_value_errors_without_cek() {
    // Encrypted value under an enabled command but no retained CEK => error
    // rather than surfacing ciphertext.
    let mut client = create_test_client();
    client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;
    let token = ae_return_value_token(
        "@out",
        ColumnValues::Bytes(vec![1, 2, 3]),
        Some(ae_crypto_metadata()),
    );
    let err = client.finalize_return_value(token).unwrap_err();
    assert!(matches!(err, crate::error::Error::ColumnEncryptionError(_)));
}

#[test]
fn attention_settlement_discards_encrypted_return_value_without_finalizing() {
    let mut client = create_test_client();
    client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;
    let token = ae_return_value_token(
        "@out",
        ColumnValues::Bytes(vec![1, 2, 3]),
        Some(ae_crypto_metadata()),
    );

    client
        .apply_attention_side_effect(Tokens::ReturnValue(token))
        .unwrap();

    assert!(client.return_values.is_empty());
    assert!(!client.transport.connection_known_dead());
}

#[test]
fn attention_settlement_captures_plain_prepexec_handle() {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

    let mut client = create_test_client();
    client.pending_capture = Some(sid(4));
    let describe = Arc::new(DescribeParameterEncryptionResult::new());
    client.pending_prepared_param_encryption = Some(Arc::clone(&describe));
    let token = ae_return_value_token("@handle", ColumnValues::Int(27), None);

    client
        .apply_attention_side_effect(Tokens::ReturnValue(token))
        .unwrap();
    client.normalize_after_attention();

    assert_eq!(client.prepared_handles.get(&sid(4)).copied(), Some(27));
    assert!(Arc::ptr_eq(
        client.prepared_param_encryption.get(&sid(4)).unwrap(),
        &describe
    ));
    assert!(client.pending_capture.is_none());
    assert!(client.pending_prepared_param_encryption.is_none());
    assert!(client.return_values.is_empty());
}

#[test]
fn attention_settlement_replays_connection_level_side_effects() {
    use crate::connection::transport::network_transport::AttentionSettlement;
    use crate::token::tokens::{
        EnvChangeContainer, EnvChangeToken, EnvChangeTokenSubType, ErrorToken,
        SessionStateToken,
    };

    let mut client = create_test_client();
    client.prepared_handles.insert(sid(1), 27);
    let tokens = vec![
        Tokens::Error(ErrorToken {
            number: 21,
            state: 1,
            severity: FATAL_ERROR_SEVERITY,
            message: "fatal server error".to_string(),
            server_name: "test-server".to_string(),
            proc_name: String::new(),
            line_number: 1,
        }),
        info_token(50_000, 10, "attention warning"),
        Tokens::EnvChange(EnvChangeToken {
            sub_type: EnvChangeTokenSubType::ResetConnection,
            change_type: EnvChangeContainer::from((0u32, 0u32)),
        }),
        Tokens::SessionState(SessionStateToken {
            sequence_number: u32::MAX,
            status: 0,
            states: Vec::new(),
        }),
    ];

    assert!(client.apply_attention_settlement(AttentionSettlement {
        tokens,
        overflowed: false,
    }));

    assert!(client.transport.connection_known_dead());
    assert_eq!(client.info_messages()[0].message, "attention warning");
    assert!(client.prepared_handles.is_empty());
    assert!(
        client
            .recovery_context
            .session_state_table
            .master_recovery_disabled
    );
}

#[test]
fn overflowing_attention_settlement_retires_the_connection() {
    use crate::connection::transport::network_transport::AttentionSettlement;

    let mut client = create_test_client();

    assert!(!client.apply_attention_settlement(AttentionSettlement {
        tokens: Vec::new(),
        overflowed: true,
    }));
    assert!(client.transport.connection_known_dead());
}

#[test]
fn finalize_return_value_decrypts_null_output() {
    // A NULL encrypted output parameter decrypts to NULL without invoking the
    // cipher.
    let mut client = create_test_client();
    client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;
    insert_test_cek(&mut client, "@out", vec![0u8; 32]);
    let token = ae_return_value_token("@out", ColumnValues::Null, Some(ae_crypto_metadata()));
    let rv = client.finalize_return_value(token).unwrap();
    assert_eq!(rv.value, ColumnValues::Null);
}

#[test]
fn finalize_return_value_errors_on_non_varbinary_ciphertext() {
    // An encrypted output parameter that did not arrive as varbinary cipher
    // bytes is a protocol violation.
    let mut client = create_test_client();
    client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;
    insert_test_cek(&mut client, "@out", vec![0u8; 32]);
    let token = ae_return_value_token("@out", ColumnValues::Int(5), Some(ae_crypto_metadata()));
    let err = client.finalize_return_value(token).unwrap_err();
    assert!(matches!(err, crate::error::Error::ColumnEncryptionError(_)));
}

#[test]
fn finalize_return_value_decrypts_ciphertext() {
    // A ciphertext output parameter decrypts to the original value using the
    // retained CEK.
    use crate::security::encryption::{AeadAes256CbcHmacSha256, ColumnEncryptionType};
    let mut client = create_test_client();
    client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;
    let cek = [0x2a_u8; 32];
    insert_test_cek(&mut client, "@out", cek.to_vec());

    // Normalized 8-byte little-endian form of an `int`, encrypted with the CEK.
    let normalized = 987_654_i64.to_le_bytes();
    let cipher = AeadAes256CbcHmacSha256::new(&cek)
        .unwrap()
        .encrypt(&normalized, ColumnEncryptionType::Randomized)
        .unwrap();
    let token = ae_return_value_token(
        "@out",
        ColumnValues::Bytes(cipher),
        Some(ae_crypto_metadata()),
    );
    let rv = client.finalize_return_value(token).unwrap();
    assert_eq!(rv.value, ColumnValues::Int(987_654));
}

// ── Reconnection orchestration tests ──

#[tokio::test]
async fn initialize_session_applies_isolation_and_drains_without_changing_recovery() {
    use crate::token::tokens::{EnvChangeContainer, EnvChangeToken};

    for (level, suffix) in [
        (
            TransactionIsolationLevel::ReadUncommitted,
            "READ UNCOMMITTED",
        ),
        (TransactionIsolationLevel::ReadCommitted, "READ COMMITTED"),
        (TransactionIsolationLevel::RepeatableRead, "REPEATABLE READ"),
        (TransactionIsolationLevel::Serializable, "SERIALIZABLE"),
        (TransactionIsolationLevel::Snapshot, "SNAPSHOT"),
    ] {
        for reuse in [false, true] {
            let mut tokens = Vec::new();
            if reuse {
                tokens.push(Tokens::EnvChange(EnvChangeToken {
                    sub_type: EnvChangeTokenSubType::ResetConnection,
                    change_type: EnvChangeContainer::from((0u32, 0u32)),
                }));
            }
            tokens.extend([done_more_with_count(0), done_no_more()]);
            let (mut client, sent) = create_capturing_client(tokens);
            client.recovery_context.session_recovery_negotiated = true;
            if reuse {
                client.prepare_reset_connection(false);
            }
            client.initialize_session(level.clone(), ()).await.unwrap();
            assert!(client.is_session_recovery_enabled());
            assert!(!client.reset_pending());
            assert!(!client.command_is_busy());
            let sql: Vec<_> = format!("SET TRANSACTION ISOLATION LEVEL {suffix}")
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            let wire = sent.lock().unwrap();
            assert!(wire.windows(sql.len()).any(|bytes| bytes == sql));
            assert_eq!(wire[1] & 0x08, if reuse { 0x08 } else { 0 });
        }
    }
}

#[tokio::test]
async fn initialize_session_rejects_invalid_isolation_and_active_transactions_before_io() {
    for active in [false, true] {
        let (mut client, sent) = create_capturing_client(vec![]);
        client.recovery_context.session_recovery_negotiated = true;
        let level = if active {
            client.execution_context.set_transaction_descriptor(42);
            TransactionIsolationLevel::ReadCommitted
        } else {
            TransactionIsolationLevel::NoChange
        };
        assert!(matches!(
            client.initialize_session(level, ()).await,
            Err(UsageError(_))
        ));
        assert!(sent.lock().unwrap().is_empty());
        assert!(client.is_session_recovery_enabled());
    }
}

#[tokio::test]
async fn initialize_session_requires_reset_ack_and_reports_delayed_errors() {
    use crate::token::tokens::{EnvChangeContainer, EnvChangeToken};

    for acknowledged in [false, true] {
        let tokens = if acknowledged {
            vec![
                Tokens::EnvChange(EnvChangeToken {
                    sub_type: EnvChangeTokenSubType::ResetConnection,
                    change_type: EnvChangeContainer::from((0u32, 0u32)),
                }),
                done_more_with_count(0),
                Tokens::Error(error_token_with_severity(16)),
                done_no_more(),
            ]
        } else {
            vec![done_no_more()]
        };
        let mut client = create_test_client_with_tokens(tokens);
        client.recovery_context.session_recovery_negotiated = true;
        client.prepare_reset_connection(false);
        let error = client
            .initialize_session(
                TransactionIsolationLevel::ReadCommitted,
                ExecuteOptions::new().on_error(BatchErrorMode::Continue),
            )
            .await
            .unwrap_err();
        if acknowledged {
            assert!(matches!(error, crate::error::Error::SqlServerError { .. }));
        } else {
            assert!(matches!(
                error,
                crate::error::Error::ConnectionResetNotAcknowledged
            ));
            assert!(client.is_connection_dead());
        }
        assert!(client.is_session_recovery_enabled());
    }
}

#[tokio::test]
async fn dropping_sent_initialization_does_not_leave_recovery_suspended() {
    let mut transport = TestTransport::new();
    transport.receive_should_hang = true;
    let sent = transport.sent.clone();
    let mut client = create_test_client_with_transport(transport);
    client.recovery_context.session_recovery_negotiated = true;
    let mut initialization =
        Box::pin(client.initialize_session(TransactionIsolationLevel::ReadCommitted, ()));
    assert!(
        initialization
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    );
    assert!(!sent.lock().unwrap().is_empty());
    drop(initialization);
    assert!(client.is_session_recovery_enabled());
}

#[tokio::test]
async fn reconnect_aborts_old_transport_without_waiting_for_graceful_shutdown() {
    let mut transport = TestTransport::new();
    transport.close_should_hang = true;
    let closes = transport.close_calls.clone();
    let mut client = create_test_client_with_transport(transport);
    client.recovery_context.session_recovery_negotiated = true;
    let result = client.reconnect(Duration::ZERO, None).await;
    assert!(matches!(
        result,
        Err(crate::error::Error::TimeoutError(_))
    ));
    assert!(client.is_connection_dead());
    assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelled_reconnect_preserves_cancellation_instead_of_retrying() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    let cancel = CancelHandle::new();
    cancel.cancel();
    assert!(matches!(
        client
            .reconnect(Duration::from_secs(10), Some(&cancel))
            .await,
        Err(crate::error::Error::OperationCancelledError(_))
    ));
}

#[tokio::test]
async fn reconnect_count_is_the_total_number_of_attempts_not_additional_retries() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = async move {
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut byte = [0];
            socket.read_exact(&mut byte).await.unwrap();
            assert_eq!(byte[0], 0x12);
        }
    };
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    let context = client.recovery_context.client_context.as_mut().unwrap();
    context
        .prepare_datasource(&format!("tcp:{},{}", address.ip(), address.port()))
        .unwrap();
    context.connect_retry_count = 3;
    context.connect_retry_interval = 1;
    context.encryption_options.mode = crate::core::EncryptionSetting::PreferOff;
    let (served, recovered) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(10), server),
        client.reconnect(Duration::from_secs(10), None),
    );
    served.unwrap_or_else(|error| {
        panic!("each recovery attempt must reach the listener: {error}; result: {recovered:?}")
    });
    assert!(matches!(
        recovered,
        Err(crate::error::Error::SessionRecoveryFailed { attempts: 3, .. })
    ));
}

#[tokio::test]
async fn recovery_without_time_for_the_next_retry_reports_timeout() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let mut client = create_test_client();
    client.transport.mark_known_dead();
    client.recovery_context.session_recovery_negotiated = true;
    let context = client.recovery_context.client_context.as_mut().unwrap();
    context
        .prepare_datasource(&format!("tcp:{},{}", address.ip(), address.port()))
        .unwrap();
    context.connect_retry_count = 2;
    context.connect_retry_interval = 10;
    context.encryption_options.mode = crate::core::EncryptionSetting::PreferOff;
    let server = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert_eq!(socket.read_u8().await.unwrap(), 0x12);
    };
    let ((), result) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(server, client.check_and_reconnect(Some(2), None))
    })
    .await
    .expect("recovery must not sleep through a 10s retry interval on a 2s budget");
    let err = result.unwrap_err();
    assert!(matches!(err, crate::error::Error::TimeoutError(_)), "{err:?}");
    assert_eq!(client.requests_admitted(), 0);
    assert!(client.is_session_recovery_enabled());
}

#[tokio::test]
async fn bulk_load_recovery_uses_remaining_lookahead_budget() {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let mut client = create_test_client();
    client.transport.close_transport().await.unwrap();
    client.recovery_context.session_recovery_negotiated = true;
    let context = client.recovery_context.client_context.as_mut().unwrap();
    context
        .prepare_datasource(&format!("tcp:{},{}", address.ip(), address.port()))
        .unwrap();
    context.connect_retry_count = 1;
    let deadline = Instant::now() + Duration::from_millis(200);
    // Keep the accepted socket open without responding to PRELOGIN.
    let server = async {
        let (_socket, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    };
    let result = tokio::time::timeout(Duration::from_millis(750), async {
        tokio::select! {
            result = client.check_connection(Some(1), None, true, Some(deadline)) => result,
            _ = server => unreachable!(),
        }
    })
    .await
    .expect("recovery must finish within the remaining subsecond budget");
    assert!(matches!(result, Err(crate::error::Error::TimeoutError(_))));
    assert_eq!(client.requests_admitted(), 0);
    assert!(Instant::now() >= deadline);

    assert!(matches!(
        client
            .check_connection(Some(1), None, true, Some(deadline))
            .await,
        Err(crate::error::Error::TimeoutError(_))
    ));
}
