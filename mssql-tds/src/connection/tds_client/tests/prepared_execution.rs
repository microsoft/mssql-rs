// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.


// A compile failure (bad syntax) returns no `@handle`, so nothing was
// materialized and the statement must not claim an identity.
#[tokio::test]
async fn execute_prepared_leaves_the_statement_unmaterialized_when_no_handle_returns() {
    use crate::token::tokens::ErrorToken;

    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(ErrorToken {
            number: 102,
            state: 1,
            severity: 15,
            message: "Incorrect syntax near 'SELCT'".to_string(),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 1,
        }),
        done_no_more(),
    ]);
    let mut statement = PreparedStatement::new("SELCT 1");
    let mut orphaned = None;

    let result = client
        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
        .await;

    assert!(result.is_err());
    assert_eq!(
        statement.id(),
        None,
        "no handle came back, so the statement was never materialized"
    );
    assert!(client.prepared_handles.is_empty());
}

// A multi-statement batch whose *later* statement fails: `execute_prepared`
// returns Ok on the first result, and the error surfaces on a subsequent
// drain. The `@handle` trails the whole batch, so capture must survive that
// error — the drain reads on past it and only the terminal DONE aborts.
#[tokio::test]
async fn handle_is_captured_when_a_later_statement_in_the_batch_errors() {
    use crate::token::tokens::ErrorToken;

    let mut client = create_capturing_client(vec![
        done_count(CurrentCommand::Insert, 1, true),
        Tokens::Error(ErrorToken {
            number: 2627,
            state: 1,
            severity: 14,
            message: "Violation of PRIMARY KEY constraint".to_string(),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 2,
        }),
        Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
        done_no_more(),
    ])
    .0;
    let mut statement = PreparedStatement::new("INSERT INTO a ...; INSERT INTO b ...;");
    let mut orphaned = None;

    client
        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
        .await
        .expect("the first statement's result is reached before the error");
    let statement_id = statement.id().expect("materialized on the first result");

    // The error only surfaces here, after execute_prepared already returned.
    assert!(client.advance().await.is_err());

    assert_eq!(
        client.prepared_handles.get(&statement_id).copied(),
        Some(9),
        "the trailing @handle must be captured while draining past the error"
    );
}

// ── PreparedStatement lifecycle & the StatementId handle map ──

#[test]
fn take_id_clears_and_returns() {
    let mut stmt = PreparedStatement::materialized_for_test("SELECT 1", sid(7));
    assert_eq!(stmt.take_id(), Some(sid(7)));
    assert!(stmt.id().is_none());
    // Second take yields nothing — the identity is gone.
    assert!(stmt.take_id().is_none());
}

#[tokio::test]
async fn unprepare_skips_absent_handle_without_rpc() {
    // The client holds no handle for this id (never materialized, or a
    // reconnect cleared the map): unprepare skips sp_unprepare. The transport
    // has no queued tokens, so a drain would error — reaching Ok proves no RPC
    // was sent.
    let mut client = create_test_client();

    client.unprepare(sid(5), ()).await.unwrap();
}

#[test]
fn reuses_prepared_requires_a_live_handle_on_a_live_connection() {
    let mut client = create_test_client();
    client.prepared_handles.insert(sid(5), 5);
    assert!(!client.reuses_prepared(&PreparedStatement::new("SELECT 1")));
    assert!(client.reuses_prepared(&PreparedStatement::materialized_for_test("SELECT 1", sid(5))));
    // A reconnect or reset cleared this one, so the execute re-declares.
    assert!(!client.reuses_prepared(&PreparedStatement::materialized_for_test("SELECT 1", sid(6))));
    // A dead connection without session recovery is not recovered, so the
    // handle is still used; with recovery it is cleared before sending.
    client.mark_connection_dead();
    assert!(client.reuses_prepared(&PreparedStatement::materialized_for_test("SELECT 1", sid(5))));
    client.recovery_context.session_recovery_negotiated = true;
    assert!(!client.reuses_prepared(&PreparedStatement::materialized_for_test("SELECT 1", sid(5))));
}

/// Inside the liveness check interval the pre-send check neither polls nor
/// recovers a closed socket, so the prediction keeps the live handle too; once
/// the interval ends, both recover.
#[tokio::test]
async fn reuses_prepared_follows_the_liveness_check_interval() {
    let mut client = create_throttled_test_client();
    client.prepared_handles.insert(sid(5), 5);
    let statement = PreparedStatement::materialized_for_test("SELECT 1", sid(5));
    client.transport.close_transport().await.unwrap();
    client
        .transport
        .restart_response_clock(Instant::now() + Duration::from_secs(3600));

    assert!(client.reuses_prepared(&statement));
    assert_eq!(client.check_and_reconnect(Some(1), None).await.unwrap(), Duration::ZERO);
    assert!(client.reuses_prepared(&statement));

    client.expire_liveness_check_for_test();
    assert!(!client.reuses_prepared(&statement));
    assert_reconnect_attempted(client.check_and_reconnect(Some(1), None).await);
}

#[test]
fn reuses_prepared_does_not_poll_a_busy_connection() {
    let mut client = create_test_client();
    client.prepared_handles.insert(sid(5), 5);
    let statement = PreparedStatement::materialized_for_test("SELECT 1", sid(5));
    assert!(client.reuses_prepared(&statement));
    // An open batch would be corrupted by the liveness poll's read.
    client.execution_context.set_has_open_batch(true);
    assert!(!client.reuses_prepared(&statement));
}

#[tokio::test]
async fn reuses_prepared_does_not_poll_during_a_streamed_write() {
    let (mut client, _sent) = create_capturing_client(Vec::new());
    let live = client.issue_statement_id();
    client.prepared_handles.insert(live, 5);
    let reused = PreparedStatement::materialized_for_test("SELECT @p", live);
    assert!(client.reuses_prepared(&reused));
    let mut streaming = PreparedStatement::new("INSERT INTO t(v) VALUES (@v)");
    let mut orphaned = None;
    let status = client
        .begin_execute_prepared(
            &mut streaming,
            vec![streamed_varbinary("@v")],
            &mut orphaned,
            (),
        )
        .await
        .unwrap();
    assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
    assert!(!client.reuses_prepared(&reused));
}

#[tokio::test]
async fn unprepare_releases_live_handle() {
    // A handle the client still holds is released via sp_unprepare. Asserting
    // on the captured wire bytes proves the RPC was actually sent — a wrongly
    // skipped release would also return Ok, leaving the DONE unread.
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
    client.prepared_handles.insert(sid(5), 5);

    client.unprepare(sid(5), ()).await.unwrap();

    // The sp_unprepare @handle positional parameter serializes as: name length
    // 0x00, status 0x00 (NONE), INTN type 0x26, max size 0x04, value length
    // 0x04, then the handle id (5) little-endian.
    let bytes = sent.lock().unwrap().clone();
    let expected = [0x00, 0x00, 0x26, 0x04, 0x04, 0x05, 0x00, 0x00, 0x00];
    assert!(
        bytes.windows(expected.len()).any(|w| w == expected),
        "a live handle must be released by sending sp_unprepare with its id on the wire"
    );
    // The map entry is evicted once the release is sent.
    assert!(!client.prepared_handles.contains_key(&sid(5)));
}

#[tokio::test]
async fn unprepare_open_batch_returns_usage_error_before_io() {
    // Parity with execute_prepared: the open-batch guard is a local check
    // reported before any recovery I/O.
    let mut client = create_test_client();
    client.execution_context.set_has_open_batch(true);

    let result = client.unprepare(sid(5), ()).await;

    assert!(matches!(result, Err(UsageError(_))));
}

#[tokio::test]
async fn unprepare_propagates_reconnect_error_when_unrecoverable() {
    // Recover-first parity with msodbcsql: a dead, unrecoverable connection
    // (open transaction) fails recovery, so unprepare surfaces that error
    // instead of sending sp_unprepare on a dead socket. The ODBC layer
    // swallows it best-effort.
    let mut client = create_test_client();
    client.prepared_handles.insert(sid(5), 5);
    client.recovery_context.session_recovery_negotiated = true;
    client.execution_context.set_transaction_descriptor(42);

    let result = client.unprepare(sid(5), ()).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn unprepare_drops_both_map_entries_even_when_the_rpc_fails() {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

    // The transport has no queued tokens, so the sp_unprepare drain fails.
    // `unprepare` consumed the identity, so nothing can reach either entry
    // again — both must be gone rather than leaving the AE entry behind.
    let mut client = create_test_client();
    client.prepared_handles.insert(sid(5), 5);
    client
        .prepared_param_encryption
        .insert(sid(5), Arc::new(DescribeParameterEncryptionResult::new()));

    assert!(client.unprepare(sid(5), ()).await.is_err());

    assert!(!client.prepared_handles.contains_key(&sid(5)));
    assert!(!client.prepared_param_encryption.contains_key(&sid(5)));
}

#[test]
fn push_return_value_routes_handle_into_map_under_pending_id() {
    let mut client = create_test_client();
    client.pending_capture = Some(sid(3));

    client.push_return_value(int_return_value(0, 9));

    assert_eq!(client.prepared_handles.get(&sid(3)).copied(), Some(9));
    // The capture is one-shot.
    assert!(client.pending_capture.is_none());
}

#[test]
fn push_return_value_pins_pending_encryption_metadata() {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

    let mut client = create_test_client();
    client.pending_capture = Some(sid(1));
    let describe = Arc::new(DescribeParameterEncryptionResult::new());
    client.pending_prepared_param_encryption = Some(Arc::clone(&describe));

    client.push_return_value(int_return_value(0, 9));

    // Metadata pinning is protocol-owned and completes in the token funnel,
    // keyed by the same StatementId as the handle.
    assert!(Arc::ptr_eq(
        client.prepared_param_encryption.get(&sid(1)).unwrap(),
        &describe
    ));
    assert!(client.pending_prepared_param_encryption.is_none());
}

#[test]
fn reused_server_handle_id_cannot_collide_across_statements() {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

    // The server may hand out the same integer handle again after a plan is
    // dropped. Keyed by StatementId, the replacement lands in its own slot
    // instead of overwriting (or being overwritten by) the prior statement's
    // metadata — the aliasing hazard an i32-keyed map required an ordered
    // evict-before-insert to avoid.
    let mut client = create_test_client();
    let dropped = Arc::new(DescribeParameterEncryptionResult::new());
    client.prepared_param_encryption.insert(sid(1), dropped);
    client.prepared_handles.insert(sid(1), 7);

    client.pending_capture = Some(sid(2));
    let replacement = Arc::new(DescribeParameterEncryptionResult::new());
    client.pending_prepared_param_encryption = Some(Arc::clone(&replacement));

    client.push_return_value(int_return_value(0, 7));

    assert!(Arc::ptr_eq(
        client.prepared_param_encryption.get(&sid(2)).unwrap(),
        &replacement
    ));
    assert_eq!(client.prepared_handles.get(&sid(2)).copied(), Some(7));
}

#[tokio::test]
async fn drain_error_after_returned_handle_retains_prepared_metadata() {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;
    use crate::token::tokens::ErrorToken;

    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(ErrorToken {
            number: 50000,
            state: 1,
            severity: 16,
            message: "prepexec failed".to_string(),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 1,
        }),
        Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
        done_no_more(),
    ]);
    client.pending_capture = Some(sid(1));
    let replacement = Arc::new(DescribeParameterEncryptionResult::new());
    client.pending_prepared_param_encryption = Some(Arc::clone(&replacement));

    client.execution_context.set_has_open_batch(true);
    client.current_result_set_has_been_read_till_end = true;
    let result = client.advance().await;

    assert!(result.is_err());
    assert_eq!(client.prepared_handles.get(&sid(1)).copied(), Some(9));
    assert!(Arc::ptr_eq(
        client.prepared_param_encryption.get(&sid(1)).unwrap(),
        &replacement
    ));
    assert!(client.pending_prepared_param_encryption.is_none());
}

#[tokio::test]
async fn returned_handle_is_available_after_terminal_done() {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

    let mut client = create_test_client_with_tokens(vec![
        Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
        done_no_more(),
    ]);
    client.execution_context.set_has_open_batch(true);
    client.current_result_set_has_been_read_till_end = true;
    client.pending_capture = Some(sid(1));
    let replacement = Arc::new(DescribeParameterEncryptionResult::new());
    client.pending_prepared_param_encryption = Some(Arc::clone(&replacement));

    assert!(matches!(client.advance().await, Ok(StatementResult::End)));

    assert_eq!(client.prepared_handles.get(&sid(1)).copied(), Some(9));
    assert!(Arc::ptr_eq(
        client.prepared_param_encryption.get(&sid(1)).unwrap(),
        &replacement
    ));
}

#[tokio::test]
async fn close_query_error_aborts_pending_prepare_capture() {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

    let mut client = create_test_client();
    client.execution_context.set_has_open_batch(true);
    client.pending_capture = Some(sid(1));
    client.pending_prepared_param_encryption =
        Some(Arc::new(DescribeParameterEncryptionResult::new()));

    assert!(client.close_query().await.is_err());
    assert!(client.pending_capture.is_none());
    assert!(client.pending_prepared_param_encryption.is_none());

    client.push_return_value(int_return_value(0, 9));
    assert!(!client.prepared_handles.contains_key(&sid(1)));
    assert!(!client.prepared_param_encryption.contains_key(&sid(1)));
}

#[tokio::test]
async fn advance_error_aborts_pending_prepare_capture() {
    let mut client = create_test_client();
    client.execution_context.set_has_open_batch(true);
    client.current_result_set_has_been_read_till_end = true;
    client.pending_capture = Some(sid(1));

    assert!(client.advance().await.is_err());
    assert!(client.pending_capture.is_none());
}

/// A drain ending on a DONE that reports a failure leaves no handle to
/// capture, whichever error flag it carries: DONE_SRVERROR stands in for
/// DONE_ERROR on a severe error (MS-TDS 2.2.7.6).
#[tokio::test]
async fn drain_ending_on_either_error_flag_aborts_pending_prepare_capture() {
    let done = |status| {
        Tokens::Done(DoneToken {
            status,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        })
    };
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        for tokens in [vec![done(flag)], vec![int_col_metadata(1), done(flag)]] {
            let mut client = create_test_client_with_tokens(tokens);
            client.pending_capture = Some(sid(1));

            assert!(client.drain_stream().await.unwrap().is_empty(), "{flag:?}");
            assert!(client.pending_capture.is_none(), "{flag:?}");
        }
    }
}

/// Request-level drains decide success from the collected ERROR tokens, so an
/// error-flagged DONE with none must fail the request, whichever flag it
/// carries and wherever it sits (MS-TDS 2.2.7.6).
#[tokio::test]
async fn request_drain_rejects_either_error_flag_without_an_error_token() {
    use crate::connection::cursor_ops::CursorClient;

    let done = |status| {
        Tokens::Done(DoneToken {
            status,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        })
    };
    let expected = "Server reported error in DONE token without preceding ERROR token";
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        let severe = flag == DoneStatus::SERVER_ERROR;
        for tokens in [
            vec![done(flag)],
            vec![done(DoneStatus::MORE | flag), done(DoneStatus::empty())],
            vec![int_col_metadata(1), done(flag)],
        ] {
            let mut client = create_test_client_with_tokens(tokens);
            client.execution_context.set_has_open_batch(true);

            let error = client.drain_stream_or_retire().await.unwrap_err();

            assert!(
                matches!(&error, crate::error::Error::ProtocolError(m) if m == expected),
                "{flag:?}: {error:?}"
            );
            assert!(!client.execution_context.has_open_batch(), "{flag:?}");
            assert_eq!(client.transport.connection_known_dead(), severe, "{flag:?}");
        }

        let mut client = create_test_client_with_tokens(vec![done(flag)]);
        client.prepared_handles.insert(sid(1), 7);
        let error = client
            .execute_sp_unprepare(sid(1), false, ())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, crate::error::Error::ProtocolError(m) if m == expected),
            "unprepare {flag:?}: {error:?}"
        );

        let mut client = create_test_client_with_tokens(vec![done(flag)]);
        let error = client.cursor_close(1, None, None).await.unwrap_err();
        assert!(
            matches!(&error, crate::error::Error::ProtocolError(m) if m == expected),
            "cursor_close {flag:?}: {error:?}"
        );
    }
}

/// A DONE that does not end the response (a DONEINPROC, or RPC_IN_BATCH,
/// MS-TDS 2.2.7.7-2.2.7.8) may carry the unexplained error flag. The drain
/// rejects the request only after reading the final DONEPROC, so a follow-up
/// that skips the liveness check reads its own reply, not that DONEPROC.
/// DONE_SRVERROR still retires the connection.
#[tokio::test]
async fn request_drain_rejection_leaves_no_token_for_a_followup_send() {
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Save,
        DtcAddress,
    }
    let unfinished: [(fn() -> TokenType, DoneStatus); 3] = [
        (|| TokenType::DoneInProc, DoneStatus::empty()),
        (|| TokenType::Done, DoneStatus::RPC_IN_BATCH),
        (|| TokenType::DoneProc, DoneStatus::RPC_IN_BATCH),
    ];
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        for (kind, status) in unfinished {
            for row_set in [false, true] {
                for next_request in [Next::Save, Next::DtcAddress] {
                    let case = format!(
                        "{:?} {status:?} {flag:?} row_set={row_set} {next_request:?}",
                        kind()
                    );
                    let mut tokens = Vec::new();
                    if row_set {
                        tokens.extend(colmetadata_single_int_bytes("a"));
                        tokens.extend(row_int_bytes(1));
                    }
                    tokens.extend(tail_done_bytes(kind(), status | flag));
                    tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()));
                    let (mut client, mut peer) = transaction_client_over_live_peer(&tokens).await;
                    client.execution_context.set_has_open_batch(true);

                    assert!(
                        matches!(
                            client.drain_stream_or_retire().await,
                            Err(crate::error::Error::ProtocolError(_))
                        ),
                        "{case}"
                    );
                    assert_eq!(
                        client.is_connection_dead(),
                        flag == DoneStatus::SERVER_ERROR,
                        "{case}"
                    );

                    let mut followup = error_token_bytes(50001, 16, "follow-up reply");
                    followup.extend(done_bytes(DONE_ERROR_FINAL));
                    let packet = TestPacketBuilder::new(PacketType::TabularResult)
                        .append_bytes(&followup)
                        .build();
                    tokio::io::AsyncWriteExt::write_all(&mut peer, &packet)
                        .await
                        .unwrap();
                    let next = tokio::time::timeout(Duration::from_secs(5), async {
                        match next_request {
                            Next::Save => client.save_transaction("point".into()).await,
                            Next::DtcAddress => client.get_dtc_address().await.map(|_| ()),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("{case}: follow-up hung"));
                    let error = next.expect_err(&format!(
                        "{case}: the follow-up read the rejected drain's final DONEPROC"
                    ));
                    if flag == DoneStatus::SERVER_ERROR && matches!(next_request, Next::Save) {
                        // The retired connection refuses a transaction request.
                        assert!(
                            matches!(error, crate::error::Error::ConnectionClosed(_)),
                            "{case}: {error:?}"
                        );
                    } else {
                        assert_eq!(expect_sql_error(error).errors[0].number, 50001, "{case}");
                    }
                }
            }
        }
    }
}

/// Live SQL Server 2025 order for an `sp_prepexec` whose prepare succeeds but
/// whose statement fails at run time (divide by zero): ERROR,
/// DONEINPROC(MORE | ERROR), RETURNVALUE(@handle), DONEPROC, with COLMETADATA
/// and ROW first when the failure lands inside a row set. The handle is valid,
/// so an error-flagged DONE with MORE must not disarm the capture before it
/// arrives, in either the top-level or the row-set arm of the drain.
#[tokio::test]
async fn drain_keeps_a_handle_returned_after_a_failed_statement() {
    use crate::token::tokens::ErrorToken;

    let tail = || {
        vec![
            Tokens::Error(ErrorToken {
                number: 8134,
                state: 1,
                severity: 16,
                message: "Divide by zero error encountered.".to_string(),
                server_name: String::new(),
                proc_name: String::new(),
                line_number: 1,
            }),
            Tokens::DoneInProc(DoneToken {
                status: DoneStatus::MORE | DoneStatus::ERROR,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            }),
            Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
            Tokens::DoneProc(DoneToken {
                status: DoneStatus::empty(),
                cur_cmd: CurrentCommand::None,
                row_count: 0,
            }),
        ]
    };
    for (arm, row_set) in [("top-level", false), ("row-set", true)] {
        let mut tokens = Vec::new();
        if row_set {
            tokens.push(int_col_metadata(1));
        }
        tokens.extend(tail());
        let mut client = create_test_client_with_tokens(tokens);
        client.pending_capture = Some(sid(1));

        let errors = client.drain_stream().await.unwrap();

        assert_eq!(errors.len(), 1, "{arm}");
        assert_eq!(errors[0].number, 8134, "{arm}");
        assert_eq!(
            client.prepared_handles.get(&sid(1)).copied(),
            Some(9),
            "{arm}"
        );
    }
}

#[tokio::test]
async fn next_row_error_aborts_pending_prepare_capture() {
    let mut client = create_test_client();
    client.current_result_set_has_been_read_till_end = false;
    client.pending_capture = Some(sid(1));

    assert!(ResultSet::next_row(&mut client).await.is_err());
    assert!(client.pending_capture.is_none());
}

#[tokio::test]
async fn next_row_into_error_aborts_pending_prepare_capture() {
    let mut client = create_test_client();
    client.current_result_set_has_been_read_till_end = false;
    client.pending_capture = Some(sid(1));
    let mut writer = DiscardRowWriter;

    assert!(
        ResultSet::next_row_into(&mut client, &mut writer)
            .await
            .is_err()
    );
    assert!(client.pending_capture.is_none());
}

#[test]
fn push_return_value_without_pending_capture_leaves_map_untouched() {
    // A reuse (sp_execute) issues no handle and arms no pending capture, so a
    // stray Int return value is surfaced as an output param, not routed into
    // the handle map.
    let mut client = create_test_client();

    client.push_return_value(int_return_value(0, 9));

    assert!(client.prepared_handles.is_empty());
    assert_eq!(
        client.retrieve_output_params().unwrap().map(|v| v.len()),
        Some(1)
    );
}

// ── execute() / current_metadata invariants ──
//
// After an execute path returns, `current_metadata` must reflect the
// current batch:
//   - DDL/DML (no COLMETADATA from the server) → `current_metadata` is None
//     and `has_open_batch` is false.
//   - Result-bearing query (COLMETADATA received) → `current_metadata`
//     points at the freshly received metadata and `has_open_batch` is true.
// No state from a prior batch is observable via `get_metadata()`.

/// Seeds a client with stale metadata + a single DONE token, runs `invoke`,
/// and asserts the no-result-set post-conditions. Failure attribution comes
/// from the calling test's name.
async fn assert_no_result_set_clears_metadata<F, T>(invoke: F)
where
    F: AsyncFnOnce(&mut TdsClient) -> TdsResult<T>,
{
    let mut client = create_test_client_with_tokens(vec![done_no_more()]);
    client.current_metadata = Some(stale_metadata());

    invoke(&mut client)
        .await
        .expect("execute path should succeed against the queued DONE token");

    assert!(
        client.current_metadata.is_none(),
        "DDL/DML must clear cached metadata so get_metadata() doesn't return stale columns"
    );
    assert!(
        !client.execution_context.has_open_batch(),
        "no result set => has_open_batch must be false"
    );
    assert!(client.get_metadata().is_empty());
}

#[tokio::test]
async fn execute_clears_stale_metadata_when_no_result_set() {
    assert_no_result_set_clears_metadata(async |c: &mut TdsClient| {
        c.execute("INSERT INTO t VALUES (1)".to_string(), ()).await
    })
    .await;
}

#[tokio::test]
async fn execute_replaces_stale_metadata_when_result_set_returned() {
    let mut client = create_test_client_with_tokens(vec![empty_col_metadata(), done_no_more()]);
    let stale = stale_metadata();
    client.current_metadata = Some(Arc::clone(&stale));

    client
        .execute("SELECT 1".to_string(), ())
        .await
        .expect("execute should consume COLMETADATA and return Ok");

    let new_metadata = client
        .current_metadata
        .as_ref()
        .expect("COLMETADATA branch must populate current_metadata");
    assert!(
        !Arc::ptr_eq(new_metadata, &stale),
        "current_metadata must point to the freshly received COLMETADATA, not the stale Arc"
    );
    assert!(
        client.execution_context.has_open_batch(),
        "result-set => has_open_batch must be true"
    );
}

// ── SQLRowCount plumbing: last_rows_affected capture / reset ──

#[tokio::test]
async fn execute_captures_dml_affected_row_count() {
    let mut client =
        create_test_client_with_tokens(vec![done_count(CurrentCommand::Update, 5, false)]);
    client
        .execute("UPDATE t SET x = 1".to_string(), ())
        .await
        .unwrap();
    assert_eq!(client.last_rows_affected(), 5);
}

#[tokio::test]
async fn execute_reports_no_row_count_for_ddl() {
    // A DONE without the COUNT flag (DDL / SET NOCOUNT ON) leaves it at -1.
    let mut client = create_test_client_with_tokens(vec![done_no_more()]);
    client
        .execute("CREATE TABLE t(i int)".to_string(), ())
        .await
        .unwrap();
    assert_eq!(client.last_rows_affected(), -1);
}

#[tokio::test]
async fn execute_reports_no_row_count_for_select() {
    // Landing on COLMETADATA (a forward-only result set) reports -1.
    let mut client = create_test_client_with_tokens(vec![empty_col_metadata(), done_no_more()]);
    client.execute("SELECT 1".to_string(), ()).await.unwrap();
    assert_eq!(client.last_rows_affected(), -1);
}

#[tokio::test]
async fn dml_then_select_batch_reports_no_row_count_for_select() {
    // UPDATE (counted, has_more) then SELECT. Statement-wise, `execute`
    // lands on the UPDATE (count 7); advancing onto the SELECT's COLMETADATA
    // must clear that count so SQLRowCount reports -1 for the forward-only
    // SELECT, not the DML count. (Copilot review AB thread.)
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Update, 7, true),
        empty_col_metadata(),
        done_no_more(),
    ]);
    client
        .execute("UPDATE t SET x = 1; SELECT * FROM t".to_string(), ())
        .await
        .unwrap();
    assert_eq!(client.last_rows_affected(), 7);
    // Advance onto the SELECT: COLMETADATA clears the DML count.
    client.advance().await.unwrap();
    assert_eq!(client.last_rows_affected(), -1);
}

#[tokio::test]
async fn row_count_resets_between_commands() {
    // A DML count from one command must not leak into the next command that
    // reports none. begin_command (on every execute* path) resets it.
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Delete, 4, false),
        done_no_more(),
    ]);
    client
        .execute("DELETE FROM t".to_string(), ())
        .await
        .unwrap();
    assert_eq!(client.last_rows_affected(), 4);
    // The second command is a DDL (no count) and must start fresh at -1.
    client
        .execute("CREATE TABLE u(i int)".to_string(), ())
        .await
        .unwrap();
    assert_eq!(client.last_rows_affected(), -1);
}

#[tokio::test]
async fn multi_dml_batch_captures_each_statement_count() {
    // A pure-DML batch surfaces one count per statement, in order. Statement-
    // wise, each count is captured as `execute`/`advance` positions on the
    // next DML boundary.
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Update, 3, true),
        done_count(CurrentCommand::Delete, 2, true),
        done_count(CurrentCommand::Insert, 1, false),
    ]);
    client
        .execute(
            "UPDATE t SET x=1; DELETE FROM t; INSERT INTO t VALUES (1)".to_string(),
            (),
        )
        .await
        .unwrap();
    assert_eq!(client.last_rows_affected(), 3);
    client.advance().await.unwrap();
    assert_eq!(client.last_rows_affected(), 2);
    client.advance().await.unwrap();
    assert_eq!(client.last_rows_affected(), 1);
    assert_eq!(client.take_dml_result_counts(), vec![3, 2, 1]);
}

/// A `DONEINPROC` carrying a DML count. Every one of these sets `DONE_MORE`
/// on the wire — the RPC's own `DONEPROC` still follows — which is exactly
/// the ambiguity the terminator look-ahead resolves.
fn done_in_proc_count(cmd: CurrentCommand, rows: u64) -> Tokens {
    Tokens::DoneInProc(DoneToken {
        status: DoneStatus::COUNT | DoneStatus::MORE,
        cur_cmd: cmd,
        row_count: rows,
    })
}

/// The terminal `DONEPROC` that closes an RPC response.
fn done_proc_final() -> Tokens {
    Tokens::DoneProc(DoneToken {
        status: DoneStatus::FINAL,
        cur_cmd: CurrentCommand::Insert,
        row_count: 0,
    })
}

fn return_status(value: i32) -> Tokens {
    Tokens::ReturnStatus(crate::token::tokens::ReturnStatusToken { value })
}

/// A single-statement `sp_executesql` DML: its `DONEINPROC` claims MORE, but
/// the only thing behind it is the RPC's `RETURNSTATUS`/`DONEPROC` trailer.
/// The batch must be reported closed so the ODBC layer leaves the statement
/// re-executable instead of parking a 0-column cursor on it (which surfaced
/// as 24000 on the second parameterized INSERT — AB#47531).
#[tokio::test]
async fn sp_executesql_single_dml_closes_the_batch() {
    let mut client = create_test_client_with_tokens(vec![
        done_in_proc_count(CurrentCommand::Insert, 1),
        return_status(0),
        done_proc_final(),
    ]);
    let cancel_handle = CancelHandle::new();
    let result = client
        .execute_sp_executesql(
            "INSERT INTO t VALUES (@P1)".to_string(),
            Vec::new(),
            ExecuteOptions::new()
                .timeout_secs(30)
                .cancel(&cancel_handle),
        )
        .await
        .unwrap();
    assert!(matches!(result, StatementResult::NoRows { .. }));
    assert!(
        !client.has_open_batch(),
        "only the RPC trailer followed, so nothing is left to navigate to"
    );
    assert_eq!(client.last_rows_affected(), 1);
    assert!(client.remaining_request_timeout.is_none());
    assert!(client.cancel_handle.is_none());
}

/// Output parameters belong to the RPC trailer and must be finalized before
/// the terminal `DONEPROC` closes the batch.
#[tokio::test]
async fn sp_executesql_output_parameters_close_the_batch() {
    let mut client = create_test_client_with_tokens(vec![
        done_in_proc_count(CurrentCommand::Insert, 1),
        return_status(0),
        Tokens::ReturnValue(ae_return_value_token("@out1", ColumnValues::Int(7), None)),
        Tokens::ReturnValue(ae_return_value_token("@out2", ColumnValues::Int(9), None)),
        done_proc_final(),
    ]);

    client
        .execute_sp_executesql("SET @out1 = 7; SET @out2 = 9".to_string(), Vec::new(), ())
        .await
        .unwrap();

    assert!(!client.has_open_batch());
    let values = client.retrieve_output_params().unwrap().unwrap();
    assert_eq!(values.len(), 2);
    assert_eq!(values[0].value, ColumnValues::Int(7));
    assert_eq!(values[1].value, ColumnValues::Int(9));
}

/// Session-state control tokens can appear in the RPC response tail and
/// must be applied without keeping the batch open.
#[tokio::test]
async fn sp_executesql_session_state_trailer_closes_the_batch() {
    let mut client = create_test_client_with_tokens(vec![
        done_in_proc_count(CurrentCommand::Insert, 1),
        return_status(0),
        Tokens::SessionState(SessionStateToken {
            sequence_number: u32::MAX,
            status: 0,
            states: Vec::new(),
        }),
        done_proc_final(),
    ]);

    client
        .execute_sp_executesql("SET NOCOUNT ON".to_string(), Vec::new(), ())
        .await
        .unwrap();

    assert!(!client.has_open_batch());
    assert!(
        client
            .recovery_context
            .session_state_table
            .master_recovery_disabled
    );
}

/// Environment changes in the RPC response tail must update connection
/// state without keeping the batch open.
#[tokio::test]
async fn sp_executesql_env_change_trailer_closes_the_batch() {
    use crate::token::tokens::{EnvChangeToken, EnvChangeTokenSubType};

    let mut client = create_test_client_with_tokens(vec![
        done_in_proc_count(CurrentCommand::Insert, 1),
        return_status(0),
        Tokens::EnvChange(EnvChangeToken {
            sub_type: EnvChangeTokenSubType::BeginTransaction,
            change_type: (0u64, 42u64).into(),
        }),
        done_proc_final(),
    ]);

    client
        .execute_sp_executesql("BEGIN TRANSACTION".to_string(), Vec::new(), ())
        .await
        .unwrap();

    assert!(!client.has_open_batch());
    assert_eq!(client.execution_context.get_transaction_descriptor(), 42);
}

/// A fully parsed output parameter that cannot be decrypted is a command
/// error, not a transport or synchronization failure.
#[tokio::test]
async fn sp_executesql_output_decryption_error_does_not_retire_connection() {
    let mut client = create_test_client_with_tokens(vec![
        done_in_proc_count(CurrentCommand::Insert, 1),
        return_status(0),
        Tokens::ReturnValue(ae_return_value_token(
            "@out",
            ColumnValues::Bytes(vec![1, 2, 3]),
            Some(ae_crypto_metadata()),
        )),
        done_proc_final(),
    ]);
    client.recovery_context.session_recovery_negotiated = true;

    let result = client
        .execute_sp_executesql(
            "SET @out = 7".to_string(),
            Vec::new(),
            ExecuteOptions::new().column_encryption(ExecutionColumnEncryptionSetting::Enabled),
        )
        .await;

    assert!(matches!(
        result,
        Err(crate::error::Error::ColumnEncryptionError(_))
    ));
    assert!(!client.has_open_batch());
    assert!(!client.transport.connection_known_dead());
    assert!(client.recovery_context.session_recovery_negotiated);
}

/// Timeout and cancellation drain through the attention acknowledgement, so
/// request state is cleared without retiring the synchronized connection.
#[tokio::test]
async fn sp_executesql_terminator_timeout_clears_request_state() {
    let errors = [
        crate::error::Error::TimeoutError(crate::error::TimeoutErrorType::String(
            "test timeout".to_string(),
        )),
        crate::error::Error::OperationCancelledError("test cancellation".to_string()),
    ];

    for error in errors {
        let transport = TestTransport::with_tokens_then_error(
            vec![done_in_proc_count(CurrentCommand::Insert, 1)],
            error,
        );
        let mut client = create_test_client_with_transport(transport);
        client.recovery_context.session_recovery_negotiated = true;
        let cancel_handle = CancelHandle::new();

        let result = client
            .execute_sp_executesql(
                "INSERT INTO t VALUES (@P1)".to_string(),
                Vec::new(),
                ExecuteOptions::new()
                    .timeout_secs(30)
                    .cancel(&cancel_handle),
            )
            .await;

        assert!(result.is_err());
        assert!(!client.has_open_batch());
        assert!(client.remaining_request_timeout.is_none());
        assert!(client.cancel_handle.is_none());
        assert!(!client.transport.connection_known_dead());
        assert!(client.recovery_context.session_recovery_negotiated);
    }
}

/// Verifies that cancelling inside a ROW both preserves the connection and
/// removes all state belonging to the cancelled result.
#[tokio::test]
async fn cancelled_row_read_normalizes_client_state_after_attention() {
    let mut response = TestPacketBuilder::new(PacketType::TabularResult)
        .append_byte(TokenType::Row as u8)
        .append_i32(42)
        .build();
    response.extend_from_slice(
        &TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&done_bytes(DoneStatus::ATTN.bits()))
            .build(),
    );
    let (transport, _written) =
        create_network_transport_with_live_peer_capturing_writes(&response);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(int_column_metadata(1));
    client.current_result_set_has_been_read_till_end = false;
    client.current_result_ended_with_done_in_proc = true;
    client.execution_context.set_has_open_batch(true);
    client.remaining_request_timeout = Some(Duration::from_secs(30));
    let cancellation = CancelHandle::new();
    client.cancel_handle = Some(cancellation.child_handle());
    cancellation.cancel();

    let mut writer = DefaultRowWriter::new(1);
    let result = client.next_row_into(&mut writer).await;

    assert!(matches!(
        result,
        Err(crate::error::Error::OperationCancelledError(_))
    ));
    assert!(client.current_metadata.is_none());
    assert!(client.current_result_set_has_been_read_till_end);
    assert!(!client.current_result_ended_with_done_in_proc);
    assert!(client.remaining_request_timeout.is_none());
    assert!(client.cancel_handle.is_none());
    assert!(!client.command_is_busy());
    assert!(!client.is_connection_dead());
}

#[tokio::test]
async fn cancel_query_does_not_wait_for_an_uncached_encryption_key() {
    use crate::query::metadata::{CekTableEntry, EncryptedCekValue};
    use crate::security::keystore::ColumnEncryptionKeyStoreProvider;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SuspendedProvider(Arc<AtomicUsize>);
    #[async_trait]
    impl ColumnEncryptionKeyStoreProvider for SuspendedProvider {
        async fn decrypt_column_encryption_key(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
        ) -> TdsResult<Vec<u8>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::future::pending().await
        }
    }

    for acknowledge in [true, false] {
        let response = if acknowledge {
            TestPacketBuilder::new(PacketType::TabularResult)
                .append_bytes(&done_bytes(DoneStatus::ATTN.bits()))
                .build()
        } else {
            Vec::new()
        };
        let (transport, mut written) =
            create_network_transport_with_live_peer_capturing_writes(&response);
        let mut client =
            create_test_client_with_any_transport(AnyTransport::network(transport));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut context = ClientContext::default();
        context.register_column_encryption_key_store_provider(
            "suspended",
            Arc::new(SuspendedProvider(Arc::clone(&calls))),
        );
        client.recovery_context.client_context = Some(Box::new(context));
        let mut metadata = (*int_column_metadata(1)).clone();
        metadata.columns[0].crypto_metadata = Some(ae_crypto_metadata());
        metadata.columns[0].flags |= 0x0800;
        metadata.cek_table = vec![CekTableEntry {
            database_id: 1,
            cek_id: 1,
            cek_version: 1,
            cek_md_version: [0; 8],
            encrypted_cek_values: vec![EncryptedCekValue {
                encrypted_key: vec![1],
                key_store_name: "suspended".to_string(),
                key_path: "test".to_string(),
                algorithm_name: "RSA_OAEP".to_string(),
            }],
        }];
        client.current_metadata = Some(Arc::new(metadata));
        client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;
        client.current_result_set_has_been_read_till_end = false;
        client.execution_context.set_has_open_batch(true);

        let started = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(3), client.cancel_query(1))
            .await
            .expect("cancellation must not wait for the key-store provider");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(result.is_ok(), acknowledge);
        assert_eq!(client.is_connection_dead(), !acknowledge);
        assert!(!client.has_open_batch());
        let attention = tokio::time::timeout(Duration::from_secs(1), written.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attention[0], PacketType::Attention as u8);
        if !acknowledge {
            assert!(started.elapsed() >= Duration::from_secs(1));
            assert!(started.elapsed() < Duration::from_secs(3));
        }
    }
}

/// A malicious or corrupt server cannot keep the trailer scanner alive
/// indefinitely by streaming control tokens without a terminal `DONEPROC`.
#[tokio::test]
async fn sp_executesql_terminator_iteration_limit_retires_connection() {
    let mut tokens = vec![done_in_proc_count(CurrentCommand::Insert, 1)];
    tokens.extend((0..10000).map(|_| return_status(0)));
    let mut client = create_test_client_with_tokens(tokens);
    client.recovery_context.session_recovery_negotiated = true;

    let result = client
        .execute_sp_executesql("INSERT INTO t VALUES (@P1)".to_string(), Vec::new(), ())
        .await;

    assert!(matches!(
        result,
        Err(crate::error::Error::ProtocolError(message))
            if message == "Too many RPC trailer tokens without terminal DONEPROC"
    ));
    assert!(!client.has_open_batch());
    assert!(client.transport.connection_known_dead());
    assert!(!client.recovery_context.session_recovery_negotiated);
}

/// The same look-ahead must not swallow a real second statement: a
/// two-statement parameterized DML batch keeps the batch open, and the
/// parked token is replayed as the next result rather than re-read from the
/// wire.
#[tokio::test]
async fn sp_executesql_second_dml_keeps_the_batch_open() {
    let mut client = create_test_client_with_tokens(vec![
        done_in_proc_count(CurrentCommand::Insert, 1),
        done_in_proc_count(CurrentCommand::Insert, 5),
        return_status(0),
        done_proc_final(),
    ]);
    client
        .execute_sp_executesql(
            "INSERT INTO t VALUES (@P1); INSERT INTO t VALUES (@P2)".to_string(),
            Vec::new(),
            (),
        )
        .await
        .unwrap();
    assert!(client.has_open_batch());
    assert_eq!(client.last_rows_affected(), 1);

    let next = client.advance().await.unwrap();
    assert!(matches!(next, StatementResult::NoRows { .. }));
    assert_eq!(client.last_rows_affected(), 5);
    assert!(!client.has_open_batch());
}

/// A row-returning statement behind the first result is likewise preserved:
/// the parked COLMETADATA becomes the next navigable result set.
#[tokio::test]
async fn sp_executesql_dml_then_select_keeps_the_select_navigable() {
    let mut client = create_test_client_with_tokens(vec![
        done_in_proc_count(CurrentCommand::Insert, 1),
        int_col_metadata(1),
        done_proc_final(),
    ]);
    client
        .execute_sp_executesql(
            "INSERT INTO t VALUES (@P1); SELECT 42".to_string(),
            Vec::new(),
            (),
        )
        .await
        .unwrap();
    assert!(client.has_open_batch());
    assert!(matches!(
        client.advance().await.unwrap(),
        StatementResult::Rows
    ));
}

/// A message-only statement (PRINT) is surfaced the same way a counted one
/// is, so it needs the same resolution — otherwise a parameterized PRINT
/// also stranded a cursor.
#[tokio::test]
async fn sp_executesql_message_only_statement_closes_the_batch() {
    let mut client = create_test_client_with_tokens(vec![
        info_token(0, 0, "printed"),
        Tokens::DoneInProc(DoneToken {
            status: DoneStatus::MORE,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
        return_status(0),
        done_proc_final(),
    ]);
    client
        .execute_sp_executesql("PRINT CAST(@P1 AS VARCHAR(10))".to_string(), Vec::new(), ())
        .await
        .unwrap();
    assert!(!client.has_open_batch());
}

/// A plain SQL batch has no `DONEPROC` trailer, so its `DONE_MORE` is
/// unambiguous and must be left alone: the second statement's count is still
/// a separate result.
#[tokio::test]
async fn plain_batch_more_flag_is_not_second_guessed() {
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Insert, 1, true),
        done_count(CurrentCommand::Insert, 1, false),
    ]);
    client
        .execute(
            "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)".to_string(),
            (),
        )
        .await
        .unwrap();
    assert!(
        client.has_open_batch(),
        "a plain batch's DONE_MORE always means another statement result"
    );
    assert!(
        client.parked_token.is_none(),
        "a plain batch's DONE_MORE needs no look-ahead"
    );
}

/// `next_rowset` collapses no-row results, but a no-row result can also be
/// the last thing in the response. Without a batch-open guard it reads on
/// and blocks (here: the mock runs dry) on a token that never arrives.
#[tokio::test]
async fn next_rowset_stops_at_a_terminal_no_row_result() {
    let mut client =
        create_test_client_with_tokens(vec![done_count(CurrentCommand::Update, 3, false)]);
    assert!(client.next_rowset().await.unwrap().is_none());
}

#[tokio::test]
async fn select_clears_preceding_dml_counts() {
    // UPDATE (counted, has_more) then SELECT: advancing onto COLMETADATA
    // clears the buffered DML counts so they are not surfaced for the SELECT.
    let mut client = create_test_client_with_tokens(vec![
        done_count(CurrentCommand::Update, 7, true),
        empty_col_metadata(),
        done_no_more(),
    ]);
    client
        .execute("UPDATE t SET x=1; SELECT * FROM t".to_string(), ())
        .await
        .unwrap();
    // Statement-wise: execute stops on the UPDATE; advancing onto the
    // SELECT's COLMETADATA clears the buffered DML counts.
    client.advance().await.unwrap();
    assert!(client.take_dml_result_counts().is_empty());
}

#[tokio::test]
async fn execute_stored_procedure_clears_stale_metadata_when_no_result_set() {
    assert_no_result_set_clears_metadata(async |c: &mut TdsClient| {
        c.execute_stored_procedure("dbo.do_work".to_string(), None, None, ())
            .await
    })
    .await;
}

#[tokio::test]
async fn execute_sp_executesql_clears_stale_metadata_when_no_result_set() {
    assert_no_result_set_clears_metadata(async |c: &mut TdsClient| {
        c.execute_sp_executesql("UPDATE t SET v = 1".to_string(), Vec::new(), ())
            .await
    })
    .await;
}

#[tokio::test]
async fn execute_sp_prepexec_clears_stale_metadata_when_no_result_set() {
    assert_no_result_set_clears_metadata(async |c: &mut TdsClient| {
        let mut orphan = None;
        c.execute_sp_prepexec_for_test(
            "UPDATE t SET v = 1".to_string(),
            Vec::new(),
            &mut orphan,
            (),
        )
        .await
        .map(|(_, result)| result)
    })
    .await;
}

// The `@handle` positional parameter of sp_prepexec serializes as:
//   0x00  positional name length
//   0x01  status flags = BY_REF_VALUE
//   0x26  TYPE_INFO type byte = INTN
//   0x04  TYPE_INFO max size = 4
//   value: length byte then little-endian bytes (length 0x00 for NULL).
// These tests pin the byte the current selection controls: the orphan's
// live handle becomes the input value of that by-reference `@handle`.

#[tokio::test]
async fn execute_sp_prepexec_sends_orphan_handle_as_byref_handle_input() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
    let orphan_id = client.issue_statement_id();
    client.prepared_handles.insert(orphan_id, 0x5152_5354);
    let mut orphan = Some(orphan_id);
    client
        .execute_sp_prepexec_for_test(
            "UPDATE t SET v = 1".to_string(),
            Vec::new(),
            &mut orphan,
            (),
        )
        .await
        .expect("sp_prepexec should succeed against the queued DONE token");

    let bytes = sent.lock().unwrap().clone();
    let expected = [0x00, 0x01, 0x26, 0x04, 0x04, 0x54, 0x53, 0x52, 0x51];
    assert!(
        bytes.windows(expected.len()).any(|w| w == expected),
        "the orphan's handle must be sent as the by-reference @handle input so the server \
         drops the prior prepared statement"
    );
}

#[tokio::test]
async fn execute_sp_prepexec_sends_null_handle_when_no_orphan() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
    let mut orphan = None;
    client
        .execute_sp_prepexec_for_test(
            "UPDATE t SET v = 1".to_string(),
            Vec::new(),
            &mut orphan,
            (),
        )
        .await
        .expect("sp_prepexec should succeed against the queued DONE token");

    let bytes = sent.lock().unwrap().clone();
    let expected_null = [0x00, 0x01, 0x26, 0x04, 0x00];
    assert!(
        bytes
            .windows(expected_null.len())
            .any(|w| w == expected_null),
        "None must send a NULL @handle input so the server prepares fresh"
    );
}

// A reconnect clears `prepared_handles`, so an orphan the caller still holds
// may name a statement with no live handle. That drop is a no-op server-side.
#[tokio::test]
async fn execute_sp_prepexec_sends_null_handle_when_orphan_has_no_live_handle() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
    let mut orphan = Some(client.issue_statement_id());
    client
        .execute_sp_prepexec_for_test(
            "UPDATE t SET v = 1".to_string(),
            Vec::new(),
            &mut orphan,
            (),
        )
        .await
        .expect("sp_prepexec should succeed against the queued DONE token");

    let bytes = sent.lock().unwrap().clone();
    let expected_null = [0x00, 0x01, 0x26, 0x04, 0x00];
    assert!(
        bytes
            .windows(expected_null.len())
            .any(|w| w == expected_null),
        "an orphan with no live handle must send a NULL @handle input"
    );
    assert_eq!(orphan, None, "the orphan is released either way");
}

#[tokio::test]
async fn execute_sp_prepexec_preserves_orphan_on_pre_send_error() {
    let mut client = create_test_client();
    let orphan_id = client.issue_statement_id();
    client.prepared_handles.insert(orphan_id, 7);
    client.execution_context.set_has_open_batch(true);
    let mut orphan = Some(orphan_id);

    let result = client
        .execute_sp_prepexec_for_test("SELECT 1".to_string(), Vec::new(), &mut orphan, ())
        .await;

    assert!(result.is_err());
    assert_eq!(orphan, Some(orphan_id));
    assert_eq!(
        client.prepared_handles.get(&orphan_id),
        Some(&7),
        "a pre-send failure must leave the orphan releasable"
    );
}

/// RPC paths keep `Abort` regardless of the mode a previous `Continue` batch
/// used: `begin_command` puts it back, so the error drains the response and
/// closes the batch as before.
#[tokio::test]
async fn execute_sp_prepexec_error_is_not_continued_by_a_previous_batch_mode() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        done_no_more(),
    ]);
    client.batch_error_mode = BatchErrorMode::Continue;
    let mut orphan = None;

    let result = client
        .execute_sp_prepexec_for_test("SELECT 1".to_string(), Vec::new(), &mut orphan, ())
        .await;

    assert!(matches!(
        result,
        Err(crate::error::Error::SqlServerError { .. })
    ));
    assert!(client.pending_capture.is_none());
    assert_eq!(client.batch_error_mode, BatchErrorMode::Abort);
    assert!(
        !client.has_open_batch(),
        "Abort drains and closes the batch"
    );
    assert!(!client.statement_error_completion_pending);
}

#[tokio::test]
async fn execute_sp_prepexec_consumes_orphan_after_send_begins() {
    let mut client = create_test_client();
    let orphan_id = client.issue_statement_id();
    client.prepared_handles.insert(orphan_id, 7);
    let mut orphan = Some(orphan_id);

    let result = client
        .execute_sp_prepexec_for_test("SELECT 1".to_string(), Vec::new(), &mut orphan, ())
        .await;

    assert!(result.is_err());
    assert_eq!(orphan, None);
    assert!(
        !client.prepared_handles.contains_key(&orphan_id),
        "once the drop crosses the send boundary the orphan's entry is dead"
    );
}

/// Registers a live server handle and Always Encrypted metadata for a fresh
/// statement, returning the id and the metadata for identity checks.
fn seed_prepared_orphan(
    client: &mut TdsClient,
    handle: i32,
) -> (
    StatementId,
    Arc<crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult>,
) {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

    let id = client.issue_statement_id();
    client.prepared_handles.insert(id, handle);
    let metadata = Arc::new(DescribeParameterEncryptionResult::new());
    client
        .prepared_param_encryption
        .insert(id, Arc::clone(&metadata));
    (id, metadata)
}

fn captured_handle_return(handle: i32) -> Tokens {
    Tokens::ReturnValue(ae_return_value_token(
        "@handle",
        ColumnValues::Int(handle),
        None,
    ))
}

// The by-reference `@handle` input carrying handle 0x5152_5354.
const ORPHAN_HANDLE_INPUT: [u8; 9] = [0x00, 0x01, 0x26, 0x04, 0x04, 0x54, 0x53, 0x52, 0x51];
const ORPHAN_HANDLE: i32 = 0x5152_5354;

#[tokio::test]
async fn execute_sp_prepexec_retains_orphan_when_cancelled_before_send() {
    let cancel = CancelHandle::new();
    let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
    transport.cancel_on_writer_creation = Some(cancel.cancel_token.clone());
    let sent = Arc::clone(&transport.sent);
    let mut client = create_test_client_with_transport(transport);
    let (orphan_id, metadata) = seed_prepared_orphan(&mut client, ORPHAN_HANDLE);
    let mut orphan = Some(orphan_id);
    let mut statement_id = None;

    let error = client
        .execute_sp_prepexec(
            "SELECT 1".to_string(),
            Vec::new(),
            &mut statement_id,
            &mut orphan,
            false,
            ExecuteOptions::new().cancel(&cancel),
        )
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        crate::error::Error::OperationCancelledError(_)
    ));
    assert!(
        sent.lock().unwrap().is_empty(),
        "nothing reached the server"
    );
    assert_eq!(orphan, Some(orphan_id));
    assert_eq!(
        client.prepared_handles.get(&orphan_id),
        Some(&ORPHAN_HANDLE)
    );
    assert!(Arc::ptr_eq(
        client.prepared_param_encryption.get(&orphan_id).unwrap(),
        &metadata
    ));
    assert_eq!(statement_id, None);
    assert!(client.pending_capture.is_none());
    assert!(!client.is_connection_dead());
    assert!(!client.has_open_batch());
}

#[tokio::test]
async fn execute_sp_prepexec_retry_after_unsent_cancel_releases_orphan_once() {
    let cancel = CancelHandle::new();
    let mut transport =
        TestTransport::with_tokens(vec![captured_handle_return(78), done_no_more()]);
    transport.cancel_on_writer_creation = Some(cancel.cancel_token.clone());
    let sent = Arc::clone(&transport.sent);
    let mut client = create_test_client_with_transport(transport);
    let (orphan_id, _metadata) = seed_prepared_orphan(&mut client, ORPHAN_HANDLE);
    let mut orphan = Some(orphan_id);
    let mut statement_id = None;

    client
        .execute_sp_prepexec(
            "SELECT 1".to_string(),
            Vec::new(),
            &mut statement_id,
            &mut orphan,
            false,
            ExecuteOptions::new().cancel(&cancel),
        )
        .await
        .unwrap_err();
    assert_eq!(orphan, Some(orphan_id));

    let (new_id, _result) = client
        .execute_sp_prepexec_for_test("SELECT 1".to_string(), Vec::new(), &mut orphan, ())
        .await
        .unwrap();

    let bytes = sent.lock().unwrap().clone();
    assert_eq!(
        bytes
            .windows(ORPHAN_HANDLE_INPUT.len())
            .filter(|w| *w == ORPHAN_HANDLE_INPUT)
            .count(),
        1,
        "only the retry reaches the server, carrying the orphan's handle"
    );
    assert_eq!(orphan, None);
    assert!(!client.prepared_handles.contains_key(&orphan_id));
    assert!(!client.prepared_param_encryption.contains_key(&orphan_id));
    assert_eq!(client.prepared_handles.get(&new_id), Some(&78));
}

#[tokio::test]
async fn execute_sp_prepexec_retains_orphan_when_serialization_fails_before_send() {
    let transport = TestTransport::with_tokens(vec![done_no_more()]);
    let sent = Arc::clone(&transport.sent);
    let mut client = create_test_client_with_transport(transport);
    let (orphan_id, metadata) = seed_prepared_orphan(&mut client, ORPHAN_HANDLE);
    let mut orphan = Some(orphan_id);
    let mut statement_id = None;
    // Past the one-byte name bound, so validation rejects it before any
    // byte is written.
    let overlong_name = RpcParameter::new(
        Some(format!("@{}", "p".repeat(300)).into()),
        StatusFlags::NONE,
        SqlType::Int(Some(1)),
    );

    let error = client
        .execute_sp_prepexec(
            "SELECT 1".to_string(),
            vec![overlong_name],
            &mut statement_id,
            &mut orphan,
            false,
            (),
        )
        .await
        .unwrap_err();

    assert!(
        matches!(error, crate::error::Error::UsageError(_)),
        "{error:?}"
    );
    assert!(
        sent.lock().unwrap().is_empty(),
        "nothing reached the server"
    );
    assert_eq!(orphan, Some(orphan_id));
    assert_eq!(
        client.prepared_handles.get(&orphan_id),
        Some(&ORPHAN_HANDLE)
    );
    assert!(Arc::ptr_eq(
        client.prepared_param_encryption.get(&orphan_id).unwrap(),
        &metadata
    ));
    assert_eq!(statement_id, None);
    assert!(client.pending_capture.is_none());
    assert!(!client.is_connection_dead());
    assert!(!client.has_open_batch());
}

#[tokio::test]
async fn execute_sp_prepexec_interrupted_send_consumes_orphan() {
    for prior_packet in [false, true] {
        let cancel = CancelHandle::new();
        let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
        transport.cancel_during_send = Some(cancel.cancel_token.clone());
        transport.sends_before_cancel = usize::from(prior_packet);
        let sent = Arc::clone(&transport.sent);
        let attentions = Arc::clone(&transport.attentions);
        let close_calls = Arc::clone(&transport.close_calls);
        let mut client = create_test_client_with_transport(transport);
        let (orphan_id, _metadata) = seed_prepared_orphan(&mut client, ORPHAN_HANDLE);
        let mut orphan = Some(orphan_id);
        let mut statement_id = None;
        // Larger than one packet, so the first send completes and the
        // second is the interrupted one.
        let sql = if prior_packet {
            "x".repeat(10_000)
        } else {
            "SELECT 1".to_string()
        };

        let error = tokio::time::timeout(
            Duration::from_secs(1),
            client.execute_sp_prepexec(
                sql,
                Vec::new(),
                &mut statement_id,
                &mut orphan,
                false,
                ExecuteOptions::new().cancel(&cancel),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();

        assert!(matches!(
            error,
            crate::error::Error::OperationCancelledError(_)
        ));
        assert!(
            client.is_connection_dead(),
            "an interrupted packet cannot be retracted"
        );
        assert_eq!(
            sent.lock().unwrap().len(),
            if prior_packet { 4096 + 8 } else { 8 },
            "no IGNORE after a partial packet"
        );
        assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            close_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "TLS shutdown must not write after interruption"
        );
        assert_eq!(orphan, None, "the server may have consumed the drop");
        assert!(!client.prepared_handles.contains_key(&orphan_id));
        assert!(!client.prepared_param_encryption.contains_key(&orphan_id));
        assert_eq!(statement_id, None);
        assert!(client.pending_capture.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn execute_sp_prepexec_dropped_mid_send_consumes_orphan() {
    let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
    transport
        .send_should_hang
        .store(true, std::sync::atomic::Ordering::SeqCst);
    transport.send_prefix_before_hang = true;
    let sent = Arc::clone(&transport.sent);
    let mut client = create_test_client_with_transport(transport);
    let (orphan_id, _metadata) = seed_prepared_orphan(&mut client, ORPHAN_HANDLE);
    let mut orphan = Some(orphan_id);
    let mut statement_id = None;

    tokio::time::timeout(
        Duration::from_secs(1),
        client.execute_sp_prepexec(
            "SELECT 1".to_string(),
            Vec::new(),
            &mut statement_id,
            &mut orphan,
            false,
            (),
        ),
    )
    .await
    .expect_err("the stalled send never completes, so the future is dropped");

    assert_eq!(sent.lock().unwrap().len(), 8, "dropped inside the packet");
    assert_eq!(orphan, None, "the server may have consumed the drop");
    assert!(!client.prepared_handles.contains_key(&orphan_id));
    assert!(!client.prepared_param_encryption.contains_key(&orphan_id));
}

#[tokio::test]
async fn execute_sp_prepexec_piggyback_releases_orphan_and_captures_new_handle() {
    let (mut client, sent) =
        create_capturing_client(vec![captured_handle_return(78), done_no_more()]);
    let (orphan_id, _metadata) = seed_prepared_orphan(&mut client, ORPHAN_HANDLE);
    let mut orphan = Some(orphan_id);

    let (new_id, _result) = client
        .execute_sp_prepexec_for_test("SELECT 1".to_string(), Vec::new(), &mut orphan, ())
        .await
        .unwrap();

    let bytes = sent.lock().unwrap().clone();
    assert!(
        bytes
            .windows(ORPHAN_HANDLE_INPUT.len())
            .any(|w| w == ORPHAN_HANDLE_INPUT),
        "the orphan's handle rides the by-reference @handle input"
    );
    assert_eq!(orphan, None);
    assert!(!client.prepared_handles.contains_key(&orphan_id));
    assert!(!client.prepared_param_encryption.contains_key(&orphan_id));
    assert_eq!(client.prepared_handles.get(&new_id), Some(&78));
}

#[tokio::test]
async fn execute_sp_prepexec_clears_stale_orphan_when_cancelled_before_send() {
    let cancel = CancelHandle::new();
    let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
    transport.cancel_on_writer_creation = Some(cancel.cancel_token.clone());
    let mut client = create_test_client_with_transport(transport);
    let mut orphan = Some(client.issue_statement_id());
    let mut statement_id = None;

    client
        .execute_sp_prepexec(
            "SELECT 1".to_string(),
            Vec::new(),
            &mut statement_id,
            &mut orphan,
            false,
            ExecuteOptions::new().cancel(&cancel),
        )
        .await
        .unwrap_err();

    assert_eq!(
        orphan, None,
        "an id with no live handle has nothing to retry"
    );
}

/// Builds an `Int` RETURNVALUE for exercising `push_return_value` directly.
/// The column metadata is irrelevant to the capture logic (which only
/// inspects the value), so a minimal INT4 descriptor is used.
fn int_return_value(ordinal: u16, value: i32) -> ReturnValue {
    use crate::datatypes::sqldatatypes::{
        FixedLengthTypes, TdsDataType, TypeInfo, TypeInfoVariant,
    };
    use crate::token::tokenitems::ReturnValueStatus;

    ReturnValue {
        param_ordinal: ordinal,
        param_name: String::new(),
        value: ColumnValues::Int(value),
        column_metadata: Box::new(ColumnMetadata {
            user_type: 0,
            flags: 0,
            data_type: TdsDataType::IntN,
            type_info: TypeInfo {
                tds_type: TdsDataType::IntN,
                length: 4,
                type_info_variant: TypeInfoVariant::FixedLen(FixedLengthTypes::Int4),
            },
            column_name: String::new(),
            multi_part_name: None,
            crypto_metadata: None,
        }),
        status: ReturnValueStatus::OutputParam,
    }
}

#[test]
fn push_return_value_captures_handle_then_surfaces_following_output_params() {
    let mut client = create_test_client();
    client.pending_capture = Some(sid(1));

    // First value = the sp_prepexec @handle: on the managed path it is
    // diverted into the handle map and NOT surfaced as a user output
    // parameter — mirroring msodbcsql, which routes it to hPrepCurrent.
    client.push_return_value(int_return_value(0, 0x0102_0304));

    assert_eq!(
        client.prepared_handles.get(&sid(1)).copied(),
        Some(0x0102_0304)
    );
    assert!(client.pending_capture.is_none(), "capture is one-shot");
    assert!(
        client.return_values.is_empty(),
        "the diverted handle must not appear in return_values"
    );
    assert!(client.get_return_values().is_empty());

    // Subsequent values are genuine output params and must be surfaced.
    client.push_return_value(int_return_value(1, 7));
    assert_eq!(client.return_values.len(), 1);
    assert!(matches!(
        client.return_values[0].value,
        ColumnValues::Int(7)
    ));
}

#[tokio::test]
async fn execute_sp_execute_clears_stale_metadata_when_no_result_set() {
    assert_no_result_set_clears_metadata(async |c: &mut TdsClient| {
        let statement_id = c.register_prepared_handle_for_test(42);
        c.execute_sp_execute_for_test(statement_id, None, None, ())
            .await
    })
    .await;
}

#[tokio::test]
async fn get_dtc_address_clears_stale_metadata_when_no_result_set() {
    assert_no_result_set_clears_metadata(async |c: &mut TdsClient| c.get_dtc_address().await)
        .await;
}

#[test]
fn effective_ce_setting_resolves_against_connection() {
    use crate::connection::client_context::{
        ColumnEncryptionSetting, ExecutionColumnEncryptionSetting as S,
    };

    let mut client = create_test_client();

    // Connection is Disabled by default: UseConnectionSetting -> Disabled.
    client.current_command_ce_setting = S::UseConnectionSetting;
    assert_eq!(client.effective_command_ce_setting(), S::Disabled);

    // Explicit per-command settings pass through unchanged.
    for setting in [S::Enabled, S::ResultSetOnly, S::Disabled] {
        client.current_command_ce_setting = setting;
        assert_eq!(client.effective_command_ce_setting(), setting);
    }

    // With the connection enabled, UseConnectionSetting -> Enabled.
    if let Some(ctx) = client.recovery_context.client_context.as_mut() {
        ctx.column_encryption_setting = ColumnEncryptionSetting::Enabled;
    }
    client.current_command_ce_setting = S::UseConnectionSetting;
    assert_eq!(client.effective_command_ce_setting(), S::Enabled);
}

#[test]
fn should_not_encrypt_when_feature_not_acknowledged() {
    use crate::connection::client_context::{
        ColumnEncryptionSetting, ExecutionColumnEncryptionSetting as S,
    };

    let mut client = create_test_client();
    if let Some(ctx) = client.recovery_context.client_context.as_mut() {
        ctx.column_encryption_setting = ColumnEncryptionSetting::Enabled;
    }
    // The test negotiated settings carry no acknowledged TCE feature, so
    // parameter encryption must not be attempted even when enabled.
    client.current_command_ce_setting = S::Enabled;
    assert!(!client.should_encrypt_parameters());
}

#[test]
fn build_sp_describe_request_names_params_and_marks_output() {
    use crate::datatypes::sqltypes::SqlType;
    use crate::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

    let params = vec![
        RpcParameter::new(
            Some("@id".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        ),
        RpcParameter::new(
            Some("@count".into()),
            StatusFlags::BY_REF_VALUE,
            SqlType::BigInt(None),
        ),
    ];

    let (tsql, params_decl) =
        TdsClient::build_stored_procedure_describe_request("dbo.my_proc", &[], &params)
            .expect("building the describe request should succeed");

    // The name is bracketed per part: it is application text on the
    // ODBC {call ...} path.
    assert_eq!(tsql, "EXEC [dbo].[my_proc] @id=@id, @count=@count OUTPUT");
    assert_eq!(params_decl, "@id int,@count bigint OUTPUT");
}

#[test]
fn build_sp_describe_request_positional_and_named() {
    use crate::datatypes::sqltypes::SqlType;
    use crate::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

    // Positional (unnamed) parameters get synthetic names bound by position
    // and precede the named parameters, which bind by name.
    let positional = vec![
        RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(1))),
        RpcParameter::new(None, StatusFlags::BY_REF_VALUE, SqlType::BigInt(None)),
    ];
    let named = vec![RpcParameter::new(
        Some("@b".into()),
        StatusFlags::NONE,
        SqlType::Int(Some(3)),
    )];

    let (tsql, params_decl) =
        TdsClient::build_stored_procedure_describe_request("proc", &positional, &named)
            .expect("building the describe request should succeed");

    assert_eq!(tsql, "EXEC [proc] @ce_pos_0, @ce_pos_1 OUTPUT, @b=@b");
    assert_eq!(params_decl, "@ce_pos_0 int,@ce_pos_1 bigint OUTPUT,@b int");
}

#[test]
fn build_sp_describe_request_rejects_synthetic_named_collision() {
    use crate::datatypes::sqltypes::SqlType;
    use crate::message::parameters::rpc_parameters::{RpcParameter, StatusFlags};

    let positional = vec![RpcParameter::new(
        None,
        StatusFlags::NONE,
        SqlType::Int(Some(1)),
    )];
    let named = vec![RpcParameter::new(
        Some("@CE_POS_0".into()),
        StatusFlags::NONE,
        SqlType::Int(Some(2)),
    )];

    let err = TdsClient::build_stored_procedure_describe_request("proc", &positional, &named)
        .expect_err("synthetic positional name collision should be rejected");

    assert!(matches!(err, UsageError(message) if message.contains("@CE_POS_0")));
}

/// A forced parameter whose row the server omits entirely from the describe
/// result must be rejected — not silently sent as plaintext. This is the
/// downgrade a describe-driven check (iterating only the server's rows) would
/// miss, so the validation iterates the supplied forced parameters instead.
#[tokio::test]
async fn apply_parameter_encryption_rejects_forced_param_omitted_from_describe() {
    use crate::datatypes::sqltypes::SqlType;
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;
    use crate::security::keystore::{CekCache, ColumnEncryptionKeyStoreProviderRegistry};

    // Server returns an empty describe result: no row for the forced param.
    let describe = DescribeParameterEncryptionResult::new();
    let providers = ColumnEncryptionKeyStoreProviderRegistry::new();
    let cek_cache = CekCache::new();
    let mut output_param_ceks = HashMap::new();

    let mut forced = RpcParameter::new(
        Some("@p1".into()),
        StatusFlags::NONE,
        SqlType::Int(Some(42)),
    )
    .with_force_column_encryption(true);
    let mut params: Vec<&mut RpcParameter> = vec![&mut forced];

    let err = TdsClient::apply_parameter_encryption(
        &describe,
        &providers,
        &cek_cache,
        &mut params,
        &mut output_param_ceks,
        &[],
        &SqlCollation {
            info: 0x0409,
            lcid_language_id: 0,
            col_flags: 0,
            sort_id: 0,
        },
    )
    .await
    .expect_err("a forced parameter omitted from the describe result must be rejected");

    assert!(
        matches!(&err, crate::error::Error::ColumnEncryptionError(message) if message.contains("ForceColumnEncryption")),
        "expected a ForceColumnEncryption column-encryption error, got: {err}"
    );
}

// ── Raw TDS token byte builders (little-endian, matching the real parsers) ──

fn message_token_bytes(
    token: crate::token::tokens::TokenType,
    number: u32,
    message: &str,
) -> Vec<u8> {
    use crate::token::parsers::common::test_utils::MockReader;
    let mut b = vec![token as u8];
    b.extend_from_slice(&0u16.to_le_bytes()); // token length (ignored by parser)
    b.extend_from_slice(&number.to_le_bytes());
    b.push(1); // state
    b.push(16); // severity
    let msg = MockReader::encode_utf16(message);
    b.extend_from_slice(&((msg.len() / 2) as u16).to_le_bytes()); // US_VARCHAR char count
    b.extend_from_slice(&msg);
    b.push(0); // server_name (B_VARCHAR, 0 chars)
    b.push(0); // proc_name (B_VARCHAR, 0 chars)
    b.extend_from_slice(&1u32.to_le_bytes()); // line number
    b
}

fn error_token_bytes(number: u32, _severity: u8, message: &str) -> Vec<u8> {
    message_token_bytes(crate::token::tokens::TokenType::Error, number, message)
}

fn info_token_bytes(number: u32, message: &str) -> Vec<u8> {
    message_token_bytes(crate::token::tokens::TokenType::Info, number, message)
}

fn done_bytes(status: u16) -> Vec<u8> {
    let mut b = vec![crate::token::tokens::TokenType::Done as u8];
    b.extend_from_slice(&status.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes()); // cur_cmd
    b.extend_from_slice(&0u64.to_le_bytes()); // row_count
    b
}

fn int_column_bytes(name: &str) -> Vec<u8> {
    use crate::token::parsers::common::test_utils::MockReader;
    let mut b = Vec::new();
    b.extend_from_slice(&0u32.to_le_bytes()); // user_type
    b.extend_from_slice(&0u16.to_le_bytes()); // flags (not nullable)
    b.push(crate::datatypes::sqldatatypes::TdsDataType::Int4 as u8);
    let name_bytes = MockReader::encode_utf16(name);
    b.push((name_bytes.len() / 2) as u8); // name length in chars
    b.extend_from_slice(&name_bytes);
    b
}

fn colmetadata_single_int_bytes(name: &str) -> Vec<u8> {
    let mut b = vec![crate::token::tokens::TokenType::ColMetadata as u8];
    b.extend_from_slice(&1u16.to_le_bytes()); // column count
    b.extend(int_column_bytes(name));
    b
}

/// A single-Int COLMETADATA as it appears on the wire when Always Encrypted
/// is negotiated: an (empty) CEK table — a `u16` count of 0 — sits between
/// the column count and the first column definition. The column itself is
/// not encrypted (flags = 0), so it carries no per-column crypto metadata.
/// Parsing these bytes without column-encryption awareness misreads the
/// CEK-table prefix as column data and desynchronizes the stream.
fn colmetadata_single_int_ae_bytes(name: &str) -> Vec<u8> {
    let mut b = vec![crate::token::tokens::TokenType::ColMetadata as u8];
    b.extend_from_slice(&1u16.to_le_bytes()); // column count
    b.extend_from_slice(&0u16.to_le_bytes()); // empty CEK table
    b.extend(int_column_bytes(name));
    b
}

/// A single COLMETADATA under Always Encrypted whose one column is
/// `FLAG_ENCRYPTED` and carries `CryptoMetadata`, while the CEK table is
/// empty. This server anomaly makes `resolve_cell_decryptor` fail fast
/// (encrypted column, no keys to resolve). The outer (ciphertext) wire type
/// is modeled as Int4 so the row payload is a fixed 4 bytes; on the drain
/// path the column must be decoded as raw ciphertext without resolving any
/// decryptor, so this failure is never triggered.
fn colmetadata_single_encrypted_int_ae_bytes(name: &str) -> Vec<u8> {
    use crate::token::parsers::common::test_utils::MockReader;
    const FLAG_ENCRYPTED: u16 = 0x0800;
    let int4 = crate::datatypes::sqldatatypes::TdsDataType::Int4 as u8;

    let mut b = vec![crate::token::tokens::TokenType::ColMetadata as u8];
    b.extend_from_slice(&1u16.to_le_bytes()); // column count
    b.extend_from_slice(&0u16.to_le_bytes()); // empty CEK table

    // Encrypted column definition.
    b.extend_from_slice(&0u32.to_le_bytes()); // user_type
    b.extend_from_slice(&FLAG_ENCRYPTED.to_le_bytes()); // flags
    b.push(int4); // ciphertext wire type
    // CryptoMetadata (has_cek_table = true, since AE is negotiated).
    b.extend_from_slice(&0u16.to_le_bytes()); // cek_table_ordinal
    b.extend_from_slice(&0u32.to_le_bytes()); // base user_type
    b.push(int4); // base data type
    b.push(2); // cipher_algorithm_id (non-custom: AEAD_AES_256_CBC_HMAC_SHA256)
    b.push(1); // encryption_type (deterministic)
    b.push(1); // normalization_rule_version
    let name_bytes = MockReader::encode_utf16(name);
    b.push((name_bytes.len() / 2) as u8);
    b.extend_from_slice(&name_bytes);
    b
}

fn colmetadata_two_int_bytes(first: &str, second: &str) -> Vec<u8> {
    let mut b = vec![crate::token::tokens::TokenType::ColMetadata as u8];
    b.extend_from_slice(&2u16.to_le_bytes()); // column count
    b.extend(int_column_bytes(first));
    b.extend(int_column_bytes(second));
    b
}

fn row_int_bytes(value: i32) -> Vec<u8> {
    let mut b = vec![crate::token::tokens::TokenType::Row as u8];
    b.extend_from_slice(&value.to_le_bytes()); // non-nullable Int4: 4 raw LE bytes
    b
}

fn row_two_int_bytes(a: i32, b_val: i32) -> Vec<u8> {
    let mut b = vec![crate::token::tokens::TokenType::Row as u8];
    b.extend_from_slice(&a.to_le_bytes());
    b.extend_from_slice(&b_val.to_le_bytes());
    b
}

/// NBCROW (0xD2) for a single Int4 column whose only value is NULL. The
/// 1-byte null bitmap has bit 0 set, so no value bytes follow.
fn nbcrow_single_null_bytes() -> Vec<u8> {
    vec![crate::token::tokens::TokenType::NbcRow as u8, 0b0000_0001]
}

const DONE_MORE_ERROR: u16 = 0x0003; // DONE_MORE | DONE_ERROR
const DONE_FINAL: u16 = 0x0000;
const DONE_ERROR_FINAL: u16 = 0x0002; // DONE_ERROR, batch complete

fn expect_sql_error(err: crate::error::Error) -> crate::error::SqlServerDiagnostics {
    match err {
        crate::error::Error::SqlServerError { diagnostics } => diagnostics,
        other => panic!("expected a SqlServerError, got: {other:?}"),
    }
}

/// Parity with go-mssqldb #410: a statement-scoped error (`RAISERROR`)
/// followed by a row-returning statement (`SELECT ...`) in the same batch.
/// On the ERROR token, `advance_to_result_boundary` drains the remainder of
/// the batch via `drain_stream`. The drain must carry the trailing result
/// set's COLMETADATA into the row-decoding path so the ROW tokens are fully
/// consumed, letting the real SQL error surface instead of a parse failure.
#[tokio::test]
async fn drain_on_error_consumes_trailing_rowset_and_surfaces_sql_error() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom")); // RAISERROR('boom', 16, 1)
    stream.extend(done_bytes(DONE_MORE_ERROR)); // stmt 1 done, batch continues
    stream.extend(colmetadata_single_int_bytes("n")); // SELECT n ...
    stream.extend(row_int_bytes(1)); // one row
    stream.extend(done_bytes(DONE_FINAL)); // end of batch

    let mut client = client_over_bytes(stream);
    let err = client
        .advance_to_result_boundary()
        .await
        .expect_err("a statement error must surface as an error");

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors.len(), 1);
    assert_eq!(diagnostics.errors[0].number, 1222);
    assert_eq!(diagnostics.errors[0].message, "boom");
}

/// After the error path drains the batch to its terminal DONE, the client
/// must be left idle: `advance_to_result_boundary`'s `Error` branch resets
/// the result-set state so a caller that calls `next_row` after `execute`
/// returned `Err` does not pass the `maybe_has_unread_rows` guard and read a
/// stream that is already fully consumed.
#[tokio::test]
async fn drain_on_error_leaves_client_idle_for_next_row() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(colmetadata_single_int_bytes("n"));
    stream.extend(row_int_bytes(1));
    stream.extend(done_bytes(DONE_FINAL));

    let mut client = client_over_bytes(stream);
    client
        .advance_to_result_boundary()
        .await
        .expect_err("a statement error must surface as an error");

    assert!(
        !client.maybe_has_unread_rows(),
        "drained error path must clear the unread-rows guard"
    );
    assert!(!client.on_rows(), "drained error path must clear metadata");
    assert!(
        !client.has_open_batch(),
        "drained error path must close the batch"
    );
}

/// When the trailing result set is truncated mid-drain (the stream ends
/// before the terminal DONE), the drain fails — but the original SQL error
/// must still surface as the primary error and the client must be left idle
/// so the failed drain does not leave the batch marked open. Covers the
/// `Err` arm of the drain in `advance_to_result_boundary`'s `Error` branch.
#[tokio::test]
async fn drain_on_error_truncated_stream_still_surfaces_sql_error() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(colmetadata_single_int_bytes("n"));
    // Stream ends here: no ROW, no terminal DONE — the drain read fails.

    let mut client = client_over_bytes(stream);
    let err = client
        .advance_to_result_boundary()
        .await
        .expect_err("a statement error must surface as an error");

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);
    assert_eq!(diagnostics.errors[0].message, "boom");
    assert!(
        !client.maybe_has_unread_rows(),
        "a failed drain must still clear the unread-rows guard"
    );
    assert!(
        !client.has_open_batch(),
        "a failed drain must still close the batch"
    );
}

/// A drain that stops partway leaves the reader at an unknown offset in the
/// response. `close_query` must still reset its own state and retire the
/// connection.
///
/// Before this fix the `?` on the drain returned early, so
/// `set_has_open_batch(false)` never ran. Every later call then failed with
/// `ALREADY_EXECUTING_ERROR` instead of the real error — the connection
/// looked permanently wedged, with no way to clear it.
#[tokio::test]
async fn close_query_drain_failure_closes_batch_and_retires_connection() {
    let mut stream = Vec::new();
    stream.extend(colmetadata_single_int_bytes("n"));
    stream.extend(row_int_bytes(1));
    // Stream ends here: no terminal DONE, so the drain read fails.

    let mut client = client_over_bytes(stream);
    client.execution_context.set_has_open_batch(true);
    client.current_result_set_has_been_read_till_end = true;

    client
        .close_query()
        .await
        .expect_err("a truncated drain must surface an error");

    assert!(
        !client.has_open_batch(),
        "a failed drain must still close the batch"
    );
    assert!(
        !client.command_is_busy(),
        "a failed drain must not leave the connection reporting ALREADY_EXECUTING_ERROR"
    );
    assert!(
        client.transport.connection_known_dead(),
        "a failed drain must retire the connection: a TDS stream cannot be \
         resynchronized from an unknown offset"
    );
    assert!(
        !client.recovery_context.session_recovery_negotiated,
        "a desynchronized session must not be silently recovered"
    );
}

/// A drain that gives up partway must retire the connection no matter which
/// call site issued it. `drain_stream_or_retire` is the one place that rule
/// lives, so pinning it here covers every site that routes through it
/// (`execute_sp_prepare`, `execute_sp_unprepare`, and the five cursor
/// operations) without duplicating this test seven times.
///
/// Those sites previously used a bare `?`, which propagated the error while
/// leaving the connection reusable *and* the batch open — the same
/// `ALREADY_EXECUTING_ERROR` masking that made the original failure look
/// like a permanent wedge.
///
/// The stream here is truncated, i.e. the transport went away, so session
/// recovery must stay armed: reconnecting is exactly the remedy for that.
#[tokio::test]
async fn drain_stream_or_retire_failure_closes_batch_and_retires_connection() {
    let mut stream = Vec::new();
    stream.extend(colmetadata_single_int_bytes("n"));
    stream.extend(row_int_bytes(1));
    // Stream ends here: no terminal DONE, so the drain read fails.

    let mut client = client_over_bytes(stream);
    client.execution_context.set_has_open_batch(true);
    client.current_result_set_has_been_read_till_end = true;
    client.recovery_context.session_recovery_negotiated = true;

    let error = client
        .drain_stream_or_retire()
        .await
        .expect_err("a truncated drain must surface an error");

    assert!(
        !client.has_open_batch(),
        "a failed drain must still close the batch"
    );
    assert!(
        !client.command_is_busy(),
        "a failed drain must not leave the connection reporting ALREADY_EXECUTING_ERROR"
    );
    assert!(
        client.transport.connection_known_dead(),
        "a failed drain must retire the connection regardless of call site"
    );
    assert!(
        TdsClient::drain_failure_lost_the_transport(&error),
        "a truncated stream must classify as transport loss, got {error:?}"
    );
    assert!(
        client.recovery_context.session_recovery_negotiated,
        "losing the transport mid-drain is what resiliency exists for; \
         disarming it turns a recoverable blip into a hard failure"
    );
}

fn cancelled_client_with_attention_ack() -> TdsClient {
    let response = TestPacketBuilder::new(PacketType::TabularResult)
        .append_bytes(&done_bytes(DoneStatus::ATTN.bits()))
        .build();
    let (transport, _written) =
        create_network_transport_with_live_peer_capturing_writes(&response);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(int_column_metadata(1));
    client.current_result_set_has_been_read_till_end = false;
    client.execution_context.set_has_open_batch(true);
    client.remaining_request_timeout = Some(Duration::from_secs(30));
    client.recovery_context.session_recovery_negotiated = true;
    let cancellation = CancelHandle::new();
    client.cancel_handle = Some(cancellation.child_handle());
    cancellation.cancel();
    client
}

/// A drain that returned the original cancellation after reaching DONE_ATTN
/// must leave the synchronized connection reusable.
#[tokio::test]
async fn drain_stream_or_retire_preserves_settled_cancellation() {
    let mut client = cancelled_client_with_attention_ack();

    let error = tokio::time::timeout(Duration::from_secs(5), client.drain_stream_or_retire())
        .await
        .expect("settled cancellation should not hang")
        .unwrap_err();

    assert!(matches!(
        error,
        crate::error::Error::OperationCancelledError(_)
    ));
    assert!(!client.has_open_batch());
    assert!(!client.transport.connection_known_dead());
    assert!(client.recovery_context.session_recovery_negotiated);
    assert!(!client.interrupted_read_settled);
}

/// Closing a query uses a separate outer drain wrapper and must apply the
/// same DONE_ATTN distinction before deciding to retire the connection.
#[tokio::test]
async fn close_query_preserves_settled_cancellation() {
    let mut client = cancelled_client_with_attention_ack();

    let error = tokio::time::timeout(Duration::from_secs(5), client.close_query())
        .await
        .expect("settled cancellation should not hang")
        .unwrap_err();

    assert!(matches!(
        error,
        crate::error::Error::OperationCancelledError(_)
    ));
    assert!(!client.has_open_batch());
    assert!(!client.transport.connection_known_dead());
    assert!(client.recovery_context.session_recovery_negotiated);
    assert!(!client.interrupted_read_settled);
}

/// A timeout/cancellation without a transport settlement is still an
/// unproven partial drain and must retire the connection.
#[tokio::test]
async fn drain_stream_or_retire_retires_unsettled_cancellation() {
    let mut client = create_test_client_with_transport(TestTransport::with_tokens_then_error(
        Vec::new(),
        crate::error::Error::OperationCancelledError("test cancellation".to_string()),
    ));
    client.execution_context.set_has_open_batch(true);
    client.recovery_context.session_recovery_negotiated = true;

    let error = client.drain_stream_or_retire().await.unwrap_err();

    assert!(matches!(
        error,
        crate::error::Error::OperationCancelledError(_)
    ));
    assert!(!client.has_open_batch());
    assert!(client.transport.connection_known_dead());
    assert!(!client.recovery_context.session_recovery_negotiated);
    assert!(!client.interrupted_read_settled);
}

/// The other half of the split: when the drain failed because the *token
/// stream* lost sync, the socket may still be perfectly healthy. Recovery
/// must be disarmed there, otherwise the next command silently reconnects
/// and papers over a decoder bug instead of surfacing it.
#[tokio::test]
async fn retire_after_failed_drain_disarms_recovery_only_for_desync() {
    let desync = crate::error::Error::ProtocolError("unexpected token".to_string());
    assert!(!TdsClient::drain_failure_lost_the_transport(&desync));

    let mut client = client_over_bytes(Vec::new());
    client.recovery_context.session_recovery_negotiated = true;
    client.retire_after_failed_drain(&desync);

    assert!(
        client.transport.connection_known_dead(),
        "a desynchronized stream must not go back to a pool"
    );
    assert!(
        !client.recovery_context.session_recovery_negotiated,
        "a desynchronized stream cannot be fixed by reconnecting"
    );
}

/// Control: the helper must stay quiet on a healthy stream. The drain
/// reaches the terminal DONE and merely reports a server-side error, so the
/// connection is still synchronized and must remain reusable — otherwise
/// every `RAISERROR` inside a prepare or cursor operation would poison a
/// pooled connection.
#[tokio::test]
async fn drain_stream_or_retire_sql_error_leaves_connection_alive() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_ERROR_FINAL));

    let mut client = client_over_bytes(stream);

    let errors = client
        .drain_stream_or_retire()
        .await
        .expect("a drain reaching the terminal DONE must succeed");

    assert_eq!(errors.len(), 1, "the ERROR token must still be collected");
    assert_eq!(errors[0].number, 1222);
    assert!(
        !client.transport.connection_known_dead(),
        "a drain that reached the terminal DONE must not retire the connection"
    );
}

/// Control: the drain surfacing a *server-reported* error must not retire
/// the connection. Here the drain reaches the terminal DONE, so the stream
/// is fully consumed and still synchronized — nothing about it is unsafe to
/// reuse. (The case where the drain itself fails is covered by
/// `error_token_with_truncated_remainder_retires_connection`.)
///
/// Without this distinction an ordinary batch like
/// `SELECT 1; RAISERROR('boom', 16, 1)` where the caller stops early would
/// poison a pooled connection every time.
#[tokio::test]
async fn close_query_drain_sql_error_leaves_connection_alive() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_ERROR_FINAL));

    let mut client = client_over_bytes(stream);
    client.execution_context.set_has_open_batch(true);
    client.current_result_set_has_been_read_till_end = true;

    let err = client
        .close_query()
        .await
        .expect_err("a server-reported error must still surface");

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);

    assert!(!client.has_open_batch(), "the batch is closed either way");
    assert!(
        !client.transport.connection_known_dead(),
        "a fully drained stream must stay usable: the error came from the \
         server, not from losing track of the stream"
    );
}

/// An ERROR token whose *drain* then fails still builds a `SqlServerError`,
/// so the error type alone cannot tell a failed batch apart from a lost
/// stream. The handler must retire the connection at the point it gives up.
#[tokio::test]
async fn error_token_with_truncated_remainder_retires_connection() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    // Stream ends here: that DONE said more was coming, so the drain fails.

    let mut client = client_over_bytes(stream);
    let err = client
        .advance_to_result_boundary()
        .await
        .expect_err("a statement error must surface as an error");

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);

    assert!(
        client.transport.connection_known_dead(),
        "a drain that gave up mid-stream must retire the connection even \
         though the error it returns is a SqlServerError"
    );
    assert!(
        !client.recovery_context.session_recovery_negotiated,
        "a desynchronized session must not be silently recovered"
    );
}

/// End-to-end version of the above through `close_query`, which exempts
/// `SqlServerError` from retirement. This pins that the exemption cannot
/// resurrect a connection whose stream was already abandoned.
#[tokio::test]
async fn close_query_sql_error_over_truncated_stream_still_retires_connection() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_MORE_ERROR));

    let mut client = client_over_bytes(stream);
    client.execution_context.set_has_open_batch(true);
    client.current_result_set_has_been_read_till_end = true;

    let err = client
        .close_query()
        .await
        .expect_err("the server-reported error must still surface");

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);

    assert!(
        client.transport.connection_known_dead(),
        "the SqlServerError exemption must not hand back a connection whose \
         stream was abandoned mid-response"
    );
}

/// Control: a drain that completes must leave the connection usable.
#[tokio::test]
async fn close_query_success_leaves_connection_alive() {
    let mut client = client_over_bytes(done_bytes(DONE_FINAL));
    client.execution_context.set_has_open_batch(true);
    client.current_result_set_has_been_read_till_end = true;

    client
        .close_query()
        .await
        .expect("a complete drain must succeed");

    assert!(
        !client.has_open_batch(),
        "a complete drain closes the batch"
    );
    assert!(
        !client.transport.connection_known_dead(),
        "a complete drain must not retire the connection"
    );
}

// ── PreparedStatement::procedure: sp_prepexecrpc / sp_execute on an RPC handle ──

/// An unnamed RETURNVALUE token at RPC ordinal `ordinal`, as SQL Server sends
/// a positional output or the `@handle` of a prepare.
fn unnamed_return_value_token(ordinal: u16, value: ColumnValues) -> Tokens {
    let mut token = ae_return_value_token("", value, None);
    token.param_ordinal = ordinal;
    Tokens::ReturnValue(token)
}

fn procedure_args() -> Vec<RpcParameter> {
    vec![
        RpcParameter::new(
            Some("@P1".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(5)),
        ),
        RpcParameter::new(
            Some("@P2".into()),
            StatusFlags::BY_REF_VALUE,
            SqlType::Int(None),
        ),
    ]
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The RPC body after `NameLenProcID` for procedure id `proc_id`:
/// [MS-TDS] 2.2.6.6 `ProcIDSwitch` (0xFFFF) then the USHORT id, little-endian.
fn rpc_body_after_proc_id(sent: &[u8], proc_id: u16) -> &[u8] {
    let mut marker = vec![0xFF, 0xFF];
    marker.extend_from_slice(&proc_id.to_le_bytes());
    let at = find(sent, &marker).expect("RPC sent by procedure id");
    &sent[at + marker.len()..]
}

/// The first execute of a procedure statement is `sp_prepexecrpc` by procedure
/// id 14 (by name, SQL Server reports RETURNSTATUS 0 instead of the procedure's
/// RETURN). Arguments: `@handle INT OUTPUT` (NULL), the procedure name as a
/// bounded `nvarchar(4000)` (no PLP), then the procedure's own values unnamed.
#[tokio::test]
async fn procedure_first_execute_sends_prepexecrpc_by_proc_id() {
    let (mut client, sent) = create_capturing_client(vec![
        return_status(7),
        unnamed_return_value_token(0, ColumnValues::Int(4)),
        unnamed_return_value_token(3, ColumnValues::Int(10)),
        done_proc_final(),
    ]);
    let mut statement = PreparedStatement::procedure("#p", " EXEC #p @P1,@P2 OUTPUT  ");
    let mut orphaned = None;

    client
        .execute_prepared(&mut statement, procedure_args(), &mut orphaned, ())
        .await
        .unwrap();

    let sent = sent.lock().unwrap().clone();
    let body = rpc_body_after_proc_id(&sent, 14);
    // OptionFlags, then `@handle`: B_VARCHAR name length 0, fByRefValue,
    // INTN(4) TYPE_INFO, NULL (length 0).
    assert_eq!(&body[..7], &[0x00, 0x00, 0x00, 0x01, 0x26, 0x04, 0x00]);
    // The name: unnamed, by value, NVARCHAR maxlen 8000 bytes, 5-byte collation,
    // USHORT byte length 4, UTF-16LE "#p".
    assert_eq!(&body[7..12], &[0x00, 0x00, 0xE7, 0x40, 0x1F]);
    assert_eq!(&body[17..23], &[0x04, 0x00, b'#', 0x00, b'p', 0x00]);
    // The procedure's values, unnamed: INTN 5 by value, INTN NULL by reference.
    assert_eq!(
        &body[23..],
        &[
            0x00, 0x00, 0x26, 0x04, 0x04, 0x05, 0x00, 0x00, 0x00, // @a = 5
            0x00, 0x01, 0x26, 0x04, 0x00, // @b OUTPUT
        ]
    );
    assert!(find(&sent, &[b'@', 0, b'P', 0]).is_none(), "no names on the wire");

    let id = statement.id().expect("materialized");
    assert_eq!(client.prepared_handles.get(&id).copied(), Some(4));
    assert_eq!(client.get_return_status(), Some(7));
    let outputs = client.get_return_values();
    assert_eq!(outputs.len(), 1, "the @handle is not an output");
    assert_eq!(outputs[0].param_name, "@P2", "ordinal 3 is the second argument");
    assert_eq!(outputs[0].value, ColumnValues::Int(10));
}

/// A live procedure handle re-executes through `sp_execute` (procedure id 12)
/// with the values by position even when the statement has no recorded
/// declaration, which would otherwise select by-name binding.
#[tokio::test]
async fn procedure_reexecute_sends_sp_execute_by_ordinal() {
    let (mut client, sent) = create_capturing_client(vec![
        return_status(7),
        unnamed_return_value_token(2, ColumnValues::Int(12)),
        done_proc_final(),
    ]);
    let mut statement = PreparedStatement::procedure("#p", " EXEC #p @P1,@P2 OUTPUT  ");
    statement.id = Some(client.register_prepared_handle_for_test(4));
    let mut orphaned = None;

    client
        .execute_prepared(&mut statement, procedure_args(), &mut orphaned, ())
        .await
        .unwrap();

    let sent = sent.lock().unwrap().clone();
    let body = rpc_body_after_proc_id(&sent, 12);
    assert_eq!(
        body,
        &[
            0x00, 0x00, // OptionFlags
            0x00, 0x00, 0x26, 0x04, 0x04, 0x04, 0x00, 0x00, 0x00, // handle 4
            0x00, 0x00, 0x26, 0x04, 0x04, 0x05, 0x00, 0x00, 0x00, // @a = 5
            0x00, 0x01, 0x26, 0x04, 0x00, // @b OUTPUT
        ]
    );
    assert_eq!(client.get_return_status(), Some(7));
    let outputs = client.get_return_values();
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].param_name, "@P2", "ordinal 2 is the second argument");
}

/// An orphaned handle rides in `@handle`, as on `sp_prepexec`; the server drops
/// it whether or not the call then succeeds, so the orphan is consumed.
#[tokio::test]
async fn procedure_prepare_piggybacks_the_orphan_in_handle() {
    let (mut client, sent) = create_capturing_client(vec![
        return_status(0),
        unnamed_return_value_token(0, ColumnValues::Int(5)),
        done_proc_final(),
    ]);
    let orphan_id = client.register_prepared_handle_for_test(9);
    let mut statement = PreparedStatement::procedure("#p", " EXEC #p  ");
    let mut orphaned = Some(orphan_id);

    client
        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
        .await
        .unwrap();

    let sent = sent.lock().unwrap().clone();
    let body = rpc_body_after_proc_id(&sent, 14);
    assert_eq!(
        &body[..11],
        &[0x00, 0x00, 0x00, 0x01, 0x26, 0x04, 0x04, 0x09, 0x00, 0x00, 0x00]
    );
    assert_eq!(orphaned, None);
    assert!(!client.prepared_handles.contains_key(&orphan_id));
    assert_eq!(
        client.prepared_handles.get(&statement.id().unwrap()).copied(),
        Some(5)
    );
}

/// A failed prepare (here an unknown procedure, error 2812) returns `@handle`
/// as NULL. It must end the capture without surfacing as an output of the
/// caller's first parameter, for `sp_prepexecrpc` and `sp_prepexec` alike.
#[tokio::test]
async fn null_prepare_handle_is_consumed_not_surfaced() {
    use crate::token::tokens::ErrorToken;

    for procedure in [true, false] {
        let mut client = create_test_client_with_tokens(vec![
            Tokens::Error(ErrorToken {
                number: 2812,
                state: 62,
                severity: 16,
                message: "Could not find stored procedure '#nope'.".to_string(),
                server_name: String::new(),
                proc_name: String::new(),
                line_number: 1,
            }),
            unnamed_return_value_token(0, ColumnValues::Null),
            done_proc_final(),
        ]);
        let mut statement = if procedure {
            PreparedStatement::procedure("#nope", " EXEC #nope @P1  ")
        } else {
            PreparedStatement::new("EXEC #nope @P1")
        };
        let mut orphaned = None;

        let result = client
            .execute_prepared(&mut statement, procedure_args(), &mut orphaned, ())
            .await;

        assert!(result.is_err(), "procedure={procedure}");
        assert_eq!(statement.id(), None, "procedure={procedure}");
        assert!(client.prepared_handles.is_empty(), "procedure={procedure}");
        assert!(client.pending_capture.is_none(), "procedure={procedure}");
        assert!(
            client.get_return_values().is_empty(),
            "the NULL @handle is not an output (procedure={procedure})"
        );
    }
}

#[test]
fn null_handle_ends_the_capture_and_later_outputs_surface() {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

    let mut client = create_test_client();
    client.pending_capture = Some(sid(1));
    client.pending_prepared_param_encryption =
        Some(Arc::new(DescribeParameterEncryptionResult::new()));
    let mut null_handle = int_return_value(0, 0);
    null_handle.value = ColumnValues::Null;

    client.push_return_value(null_handle);
    assert!(client.pending_capture.is_none());
    assert!(client.pending_prepared_param_encryption.is_none());
    assert!(client.prepared_handles.is_empty());
    assert!(client.return_values.is_empty());

    client.push_return_value(int_return_value(0, 7));
    assert_eq!(client.return_values.len(), 1, "capture is one-shot");
}

/// Shapes the procedure route cannot send are refused before anything is
/// written or the command boundary opens.
#[tokio::test]
async fn unsupported_procedure_calls_are_refused_before_io() {
    let too_long = "p".repeat(4001);
    for name in ["", too_long.as_str()] {
        let (mut client, sent) = create_capturing_client(Vec::new());
        let mut statement = PreparedStatement::procedure(name, " EXEC p  ");
        let mut orphaned = Some(client.register_prepared_handle_for_test(3));
        let err = client
            .execute_prepared(&mut statement, procedure_args(), &mut orphaned, ())
            .await
            .expect_err("invalid procedure name");
        assert!(matches!(err, UsageError(_)), "name length {}", name.len());
        assert!(sent.lock().unwrap().is_empty());
        assert!(orphaned.is_some(), "the orphan stays with the caller");
        assert!(!client.command_is_busy());
    }

    let (mut client, sent) = create_capturing_client(Vec::new());
    let mut statement = PreparedStatement::procedure("p", " EXEC p @P1  ");
    let err = client
        .execute_prepared_batch(
            &mut statement,
            vec![Ok((0, vec![RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(1)))]))],
            &mut None,
            (),
        )
        .await
        .expect_err("procedure statements do not batch");
    assert!(matches!(err, UsageError(_)));

    let err = client
        .begin_execute_prepared(
            &mut statement,
            vec![streamed_varbinary("@P1")],
            &mut None,
            (),
        )
        .await
        .expect_err("procedure statements do not stream");
    assert!(matches!(err, UsageError(_)));
    assert!(sent.lock().unwrap().is_empty());
    assert!(!client.command_is_busy());
}

/// The route does not describe parameters, so it refuses Always Encrypted
/// rather than send plaintext.
#[tokio::test]
async fn procedure_call_is_refused_under_always_encrypted() {
    use crate::connection::client_context::ExecutionColumnEncryptionSetting;
    use crate::message::features::always_encrypted::AlwaysEncryptedFeature;
    use crate::message::login::Feature;

    let mut negotiated_settings =
        crate::handler::handler_factory::create_test_negotiated_settings_internal();
    let mut feature = AlwaysEncryptedFeature::default();
    feature.set_acknowledged(true);
    negotiated_settings
        .session_settings
        .supported_features
        .push(Box::new(feature));
    let transport = TestTransport::new();
    let sent = Arc::clone(&transport.sent);
    let mut client = TdsClient::new(
        AnyTransport::dynamic(transport),
        negotiated_settings,
        crate::connection::execution_context::ExecutionContext::new(),
        ClientContext::with_data_source("tcp:localhost,1433"),
        Vec::new(),
    );

    for live in [false, true] {
        let mut statement = PreparedStatement::procedure("p", " EXEC p @P1  ");
        if live {
            statement.id = Some(client.register_prepared_handle_for_test(4));
        }
        let err = client
            .execute_prepared(
                &mut statement,
                procedure_args(),
                &mut None,
                ExecuteOptions::new().column_encryption(ExecutionColumnEncryptionSetting::Enabled),
            )
            .await
            .expect_err("encrypted procedure call");
        assert!(matches!(err, UsageError(_)), "live handle = {live}");
        assert!(sent.lock().unwrap().is_empty());
    }
}
