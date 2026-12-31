// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.


/// Control: the same statement error followed by a *no-row* statement drains
/// cleanly and surfaces the real SQL error.
#[tokio::test]
async fn drain_on_error_surfaces_sql_error_without_trailing_rowset() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(done_bytes(DONE_FINAL));

    let mut client = client_over_bytes(stream);
    let err = client
        .advance_to_result_boundary()
        .await
        .expect_err("a statement error must surface as an error");

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);
}

/// The trailing result set can carry multiple multi-column rows; every ROW
/// must be consumed before the terminal DONE is reached.
#[tokio::test]
async fn drain_on_error_consumes_multi_row_multi_column_rowset() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1205, 16, "deadlock"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(colmetadata_two_int_bytes("a", "b"));
    stream.extend(row_two_int_bytes(1, 2));
    stream.extend(row_two_int_bytes(3, 4));
    stream.extend(row_two_int_bytes(5, 6));
    stream.extend(done_bytes(DONE_FINAL));

    let mut client = client_over_bytes(stream);
    let err = client.advance_to_result_boundary().await.unwrap_err();

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1205);
}

/// NBCROW rows (null-bitmap-compressed) in the trailing result set are
/// consumed through the same row-decoding path.
#[tokio::test]
async fn drain_on_error_consumes_nbcrow_rows() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(colmetadata_single_int_bytes("n"));
    stream.extend(nbcrow_single_null_bytes());
    stream.extend(row_int_bytes(7));
    stream.extend(done_bytes(DONE_FINAL));

    let mut client = client_over_bytes(stream);
    let err = client.advance_to_result_boundary().await.unwrap_err();

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);
}

/// Multiple trailing result sets after the error (each COLMETADATA / ROWs /
/// DONE-with-more) are drained one after another until the final DONE.
#[tokio::test]
async fn drain_on_error_consumes_multiple_trailing_rowsets() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(colmetadata_single_int_bytes("a"));
    stream.extend(row_int_bytes(1));
    stream.extend(done_bytes(0x0001)); // DONE_MORE, result set 1 ends
    stream.extend(colmetadata_single_int_bytes("b"));
    stream.extend(row_int_bytes(2));
    stream.extend(row_int_bytes(3));
    stream.extend(done_bytes(DONE_FINAL));

    let mut client = client_over_bytes(stream);
    let err = client.advance_to_result_boundary().await.unwrap_err();

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);
}

/// An ERROR token that appears *inside* the trailing result set (after its
/// rows) is collected alongside the first error, and INFO tokens are
/// captured as informational messages.
#[tokio::test]
async fn drain_collects_secondary_error_and_info_tokens() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "first"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(colmetadata_single_int_bytes("n"));
    stream.extend(row_int_bytes(1));
    stream.extend(info_token_bytes(50000, "just fyi"));
    stream.extend(error_token_bytes(50001, 16, "second"));
    stream.extend(done_bytes(DONE_FINAL));

    let mut client = client_over_bytes(stream);
    let err = client.advance_to_result_boundary().await.unwrap_err();

    let diagnostics = expect_sql_error(err);
    let numbers: Vec<u32> = diagnostics.errors.iter().map(|e| e.number).collect();
    assert_eq!(numbers, vec![1222, 50001]);
}

/// A COLMETADATA arriving before the current result set's DONE is a protocol
/// violation, so the drain aborts rather than silently mis-parsing it. The
/// abort is *contained*: the original statement error stays primary and the
/// client is left idle, so the caller sees the real SQL error (1222) instead
/// of the internal protocol detail, and a failed drain never leaves the
/// batch marked open.
#[tokio::test]
async fn drain_rejects_colmetadata_before_result_set_done() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "boom"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(colmetadata_single_int_bytes("a"));
    stream.extend(row_int_bytes(1));
    stream.extend(colmetadata_single_int_bytes("b")); // no DONE before new metadata
    stream.extend(row_int_bytes(2));
    stream.extend(done_bytes(DONE_FINAL));

    let mut client = client_over_bytes(stream);
    let err = client.advance_to_result_boundary().await.unwrap_err();

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);
    assert!(
        !client.maybe_has_unread_rows(),
        "a contained drain failure must still clear the unread-rows guard"
    );
    assert!(
        !client.has_open_batch(),
        "a contained drain failure must still close the batch"
    );
}

/// Regression guard for the drain's Always Encrypted awareness: when column
/// encryption is negotiated, a trailing result set's COLMETADATA carries a
/// CEK-table prefix (empty here). The drain's top-level token read must use
/// the same ColumnEncryption context as the normal read path, or those two
/// prefix bytes are misread as column data and the stream desynchronizes —
/// exactly the corruption this drain exists to prevent. Reading with
/// `ParserContext::None` here surfaces a parse error instead of the SQL
/// error, so this test fails without the fix.
#[tokio::test]
async fn drain_parses_trailing_rowset_metadata_under_column_encryption() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "lock timeout"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(colmetadata_single_int_ae_bytes("a"));
    stream.extend(row_int_bytes(7));
    stream.extend(done_bytes(DONE_FINAL));

    let mut client = client_over_bytes_with_ae(stream);
    let err = client.advance_to_result_boundary().await.unwrap_err();

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);
}

/// Blocking-review regression guard: the drain must not resolve a cell
/// decryptor for a discarded result set. Here the trailing result set has a
/// `FLAG_ENCRYPTED` column whose CEK table is empty — an anomaly that makes
/// `resolve_cell_decryptor` fail fast. Resolving a decryptor on the drain
/// path would surface that `Err` and mask the real SQL error. The fix
/// decodes the encrypted column as raw ciphertext instead, so error 1222
/// still surfaces and the batch is fully drained.
#[tokio::test]
async fn drain_does_not_resolve_decryptor_for_discarded_encrypted_rowset() {
    let mut stream = Vec::new();
    stream.extend(error_token_bytes(1222, 16, "lock timeout"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend(colmetadata_single_encrypted_int_ae_bytes("secret"));
    stream.extend(row_int_bytes(0x1122_3344)); // 4 ciphertext bytes, discarded
    stream.extend(done_bytes(DONE_FINAL));

    let mut client = client_over_bytes_with_ae(stream);
    // Enable column encryption for this command so the pre-fix drain would
    // actually resolve a decryptor (and fail fast on the empty CEK table).
    // With the fix, the drain ignores this and decodes raw ciphertext.
    client.current_command_ce_setting =
        crate::connection::client_context::ExecutionColumnEncryptionSetting::Enabled;
    let err = client.advance_to_result_boundary().await.unwrap_err();

    let diagnostics = expect_sql_error(err);
    assert_eq!(diagnostics.errors[0].number, 1222);
}

/// The drain's top-level loop must apply the side effects of the control
/// tokens it walks past — collecting ERROR diagnostics, recording INFO
/// messages, applying ENVCHANGE, session-state and return-value/status
/// tokens — before the terminal DONE ends the batch. This exercises the
/// `apply_drain_side_effect` dispatch reached from `drain_stream` directly
/// (no trailing row set), complementing the byte-level row-drain tests.
#[tokio::test]
async fn drain_applies_side_effects_of_control_tokens() {
    use crate::token::tokens::{
        EnvChangeContainer, EnvChangeToken, EnvChangeTokenSubType, ErrorToken, OrderToken,
        ReturnStatusToken, SessionStateToken,
    };

    let tokens = vec![
        Tokens::Error(ErrorToken {
            number: 1205,
            state: 51,
            severity: 13,
            message: "deadlock victim".to_string(),
            server_name: "test-server".to_string(),
            proc_name: String::new(),
            line_number: 1,
        }),
        info_token(50_000, 10, "printed message"),
        Tokens::EnvChange(EnvChangeToken {
            sub_type: EnvChangeTokenSubType::ResetConnection,
            change_type: EnvChangeContainer::from((0u32, 0u32)),
        }),
        Tokens::SessionState(SessionStateToken {
            sequence_number: u32::MAX,
            status: 0,
            states: Vec::new(),
        }),
        Tokens::ReturnValue(ae_return_value_token("@out", ColumnValues::Int(7), None)),
        Tokens::ReturnStatus(ReturnStatusToken { value: 3 }),
        // A token the drain neither steers on nor records: exercised only to
        // prove it is skipped without aborting the drain.
        Tokens::Order(OrderToken {
            _order_columns: Vec::new(),
        }),
        done_no_more(),
    ];

    let mut client = create_test_client_with_tokens(tokens);
    let errors = client.drain_stream().await.unwrap();

    assert_eq!(errors.len(), 1, "the ERROR token must be collected");
    assert_eq!(errors[0].number, 1205);
    assert!(matches!(
        client.last_return_status,
        ReturnStatus::Received(3)
    ));
    assert_eq!(
        client.return_values.len(),
        1,
        "the RETURNVALUE must be surfaced as an output parameter"
    );
}

// ── Batched prepared RPC execution ──

fn batch_done_in_proc(rows: u64) -> Tokens {
    Tokens::DoneInProc(DoneToken {
        status: DoneStatus::MORE | DoneStatus::COUNT,
        cur_cmd: CurrentCommand::Insert,
        row_count: rows,
    })
}

fn batch_done_proc(more: bool, error: bool) -> Tokens {
    let mut status = if more {
        DoneStatus::RPC_IN_BATCH
    } else {
        DoneStatus::FINAL
    };
    if error {
        status |= DoneStatus::ERROR;
    }
    Tokens::DoneProc(DoneToken {
        status,
        cur_cmd: CurrentCommand::None,
        row_count: 0,
    })
}

#[tokio::test]
async fn prepared_batch_serializes_two_rpc_commands_in_one_message() {
    let tokens = vec![
        batch_done_in_proc(1),
        batch_done_proc(true, false),
        batch_done_in_proc(1),
        batch_done_proc(false, false),
    ];
    let (mut client, sent) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let rows = vec![
        Ok((
            3,
            vec![RpcParameter::new(
                Some("@P1".into()),
                StatusFlags::NONE,
                SqlType::Int(Some(10)),
            )],
        )),
        Ok((
            7,
            vec![RpcParameter::new(
                Some("@P1".into()),
                StatusFlags::NONE,
                SqlType::Int(Some(20)),
            )],
        )),
    ];

    let result = client
        .execute_sp_execute_batch_for_test(statement_id, rows)
        .await
        .expect("batched sp_execute should succeed");
    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.rows[0].row_index, 3);
    assert_eq!(result.rows[0].rows_affected, Some(1));
    assert_eq!(result.rows[1].row_index, 7);
    assert_eq!(result.rows[1].rows_affected, Some(1));
    assert_eq!(result.total_rows_affected(), Some(2));

    let wire = sent.lock().unwrap();
    let packet_len = u16::from_be_bytes([wire[2], wire[3]]) as usize;
    assert_eq!(
        packet_len,
        wire.len(),
        "batch must be one logical TDS message"
    );
    assert_eq!(wire[0], PacketType::RpcRequest as u8);
    assert_ne!(
        wire[1] & crate::message::messages::PacketStatusFlags::Eom as u8,
        0
    );
    let payload = reassemble_sent(&wire);
    let proc_marker = [0xff, 0xff, RpcProcs::Execute as u8, 0, 0, 0];
    assert_eq!(
        payload
            .windows(proc_marker.len())
            .filter(|window| *window == proc_marker)
            .count(),
        2
    );
    let delimiter_and_proc = [0xff, 0xff, 0xff, RpcProcs::Execute as u8, 0, 0, 0];
    assert!(
        payload
            .windows(delimiter_and_proc.len())
            .any(|window| window == delimiter_and_proc)
    );
}

#[tokio::test]
async fn prepared_batch_skips_a_row_that_fails_to_build() {
    let tokens = vec![
        batch_done_in_proc(1),
        batch_done_proc(true, false),
        batch_done_in_proc(1),
        batch_done_proc(false, false),
    ];
    let (mut client, sent) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let int_row = |index: usize, value: i32| {
        Ok((
            index,
            vec![RpcParameter::new(
                Some("@P1".into()),
                StatusFlags::NONE,
                SqlType::Int(Some(value)),
            )],
        ))
    };
    let rows = vec![
        int_row(3, 10),
        Err(UsageError("row 5 changed after validation".to_string())),
        int_row(7, 20),
    ];

    let result = client
        .execute_sp_execute_batch_for_test(statement_id, rows)
        .await
        .expect("a row that fails to build must not fail the batch");

    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.rows[0].row_index, 3);
    assert_eq!(result.rows[1].row_index, 7);

    // The skipped row must leave no trace on the wire: two commands joined
    // by exactly one delimiter, in one complete message.
    let wire = sent.lock().unwrap();
    let packet_len = u16::from_be_bytes([wire[2], wire[3]]) as usize;
    assert_eq!(
        packet_len,
        wire.len(),
        "a skipped row must still leave one complete TDS message"
    );
    assert_ne!(
        wire[1] & crate::message::messages::PacketStatusFlags::Eom as u8,
        0
    );
    let payload = reassemble_sent(&wire);
    let proc_marker = [0xff, 0xff, RpcProcs::Execute as u8, 0, 0, 0];
    assert_eq!(
        payload
            .windows(proc_marker.len())
            .filter(|window| *window == proc_marker)
            .count(),
        2,
        "the failed row must not have contributed a command"
    );
}

#[tokio::test]
async fn prepared_batch_correlates_a_server_error_to_its_row() {
    let tokens = vec![
        batch_done_in_proc(1),
        batch_done_proc(true, false),
        Tokens::Error(crate::token::tokens::ErrorToken {
            number: 2627,
            state: 1,
            severity: 14,
            message: "duplicate key".to_string(),
            server_name: "test-server".to_string(),
            proc_name: String::new(),
            line_number: 1,
        }),
        batch_done_proc(false, true),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let rows = vec![Ok((0, Vec::new())), Ok((1, Vec::new()))];

    let result = client
        .execute_sp_execute_batch_for_test(statement_id, rows)
        .await
        .expect("row-scoped SQL errors should remain correlated results");
    assert!(result.rows[0].errors.is_empty());
    assert_eq!(result.rows[1].errors.len(), 1);
    assert_eq!(result.rows[1].errors[0].number, 2627);
    assert!(result.complete);
}

/// msodbcsql files a parameter array's diagnostics under the set whose RPC
/// raised them, so each ERROR and INFO carries the application's set index,
/// whether the batch is drained or read set by set.
#[tokio::test]
async fn prepared_batch_diagnostics_carry_their_parameter_set() {
    let error = |number| {
        Tokens::Error(crate::token::tokens::ErrorToken {
            number,
            state: 1,
            severity: 16,
            message: "failed".to_string(),
            server_name: "test-server".to_string(),
            proc_name: String::new(),
            line_number: 1,
        })
    };
    let tokens = || {
        vec![
            error(50000),
            batch_done_proc(true, true),
            error(2627),
            info_token(3621, 0, "The statement has been terminated."),
            batch_done_proc(false, true),
        ]
    };
    let rows = || vec![Ok((3, Vec::new())), Ok((7, Vec::new()))];

    let (mut drained, _) = create_capturing_client(tokens());
    let statement_id = drained.register_prepared_handle_for_test(42);
    let result = drained
        .execute_sp_execute_batch_for_test(statement_id, rows())
        .await
        .unwrap();
    let (mut preserved, _) = create_capturing_client(tokens());
    let statement_id = preserved.register_prepared_handle_for_test(42);
    let mut statement = PreparedStatement::materialized_for_test("q", statement_id);
    let streamed = preserved
        .begin_execute_prepared_batch(&mut statement, rows(), &mut None, ())
        .await
        .unwrap();

    for (result, client) in [(result, &mut drained), (streamed, &mut preserved)] {
        assert_eq!(result.rows[0].errors[0].parameter_set, Some(3));
        assert_eq!(result.rows[1].errors[0].parameter_set, Some(7));
        let messages = client.take_info_messages();
        assert_eq!(messages[0].number, 3621);
        assert_eq!(messages[0].parameter_set, Some(7));
    }
}

#[tokio::test]
async fn prepared_batch_preserves_an_early_batch_aborting_error() {
    let tokens = vec![
        batch_done_in_proc(1),
        batch_done_proc(true, false),
        Tokens::Error(crate::token::tokens::ErrorToken {
            number: 8115,
            state: 1,
            severity: 16,
            message: "arithmetic overflow".to_string(),
            server_name: "test-server".to_string(),
            proc_name: String::new(),
            line_number: 1,
        }),
        batch_done_proc(false, true),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let rows = vec![
        Ok((0, Vec::new())),
        Ok((1, Vec::new())),
        Ok((2, Vec::new())),
    ];

    let result = client
        .execute_sp_execute_batch_for_test(statement_id, rows)
        .await
        .expect("batch-aborting SQL errors remain row results");
    assert!(!result.complete);
    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.rows[1].errors[0].number, 8115);
    assert_eq!(result.total_rows_affected(), Some(1));
    assert!(!client.is_connection_dead());
}

#[tokio::test]
async fn prepared_batch_rejects_either_error_flag_without_an_error_token() {
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        let failed = |status| {
            Tokens::DoneProc(DoneToken {
                status,
                cur_cmd: CurrentCommand::None,
                row_count: 0,
            })
        };
        let in_proc = |status| {
            Tokens::DoneInProc(DoneToken {
                status: DoneStatus::MORE | status,
                cur_cmd: CurrentCommand::Select,
                row_count: 0,
            })
        };
        for tokens in [
            vec![failed(flag)],
            vec![batch_done_in_proc(1), failed(flag)],
            vec![in_proc(flag), batch_done_proc(false, false)],
            vec![
                empty_col_metadata(),
                in_proc(flag),
                batch_done_proc(false, false),
            ],
        ] {
            let (mut client, _) = create_capturing_client(tokens);
            let statement_id = client.register_prepared_handle_for_test(42);

            match client
                .execute_sp_execute_batch_for_test(statement_id, vec![Ok((0, Vec::new()))])
                .await
            {
                Err(crate::error::Error::ProtocolError(message)) => assert_eq!(
                    message,
                    "Server reported an error for a batched RPC without an ERROR token"
                ),
                other => panic!("{flag:?}: expected a protocol error, got {other:?}"),
            }
            assert!(client.is_connection_dead(), "{flag:?}");
        }
    }
}

#[tokio::test]
async fn prepared_batch_rejection_drops_the_stream_before_a_followup_send() {
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Save,
        DtcAddress,
    }
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        for streaming in [false, true] {
            for next_request in [Next::Save, Next::DtcAddress] {
                let case = format!("{flag:?} streaming={streaming} {next_request:?}");
                let tokens = [
                    tail_done_bytes(TokenType::DoneInProc, DoneStatus::MORE | flag),
                    tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()),
                ]
                .concat();
                let (mut client, _peer) = transaction_client_over_live_peer(&tokens).await;
                let statement_id = client.register_prepared_handle_for_test(42);

                let error = if streaming {
                    let mut statement =
                        PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
                    client
                        .begin_execute_prepared_batch(
                            &mut statement,
                            vec![Ok((0, Vec::new()))],
                            &mut None,
                            (),
                        )
                        .await
                        .map(|_| ())
                        .unwrap_err()
                } else {
                    client
                        .execute_sp_execute_batch_for_test(statement_id, vec![Ok((0, Vec::new()))])
                        .await
                        .map(|_| ())
                        .unwrap_err()
                };
                assert!(
                    matches!(&error, crate::error::Error::ProtocolError(m)
                        if m == "Server reported an error for a batched RPC without an ERROR token"),
                    "{case}: {error:?}"
                );
                // The DONEINPROC leaves the response unread, a desync. Only the
                // non-streaming case pins the reject site: a streaming `begin`
                // retires again through `abandon_prepared_batch` on any error.
                assert!(
                    !client.recovery_context.session_recovery_negotiated,
                    "{case}: the unread rejection left session recovery armed"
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
                    "{case}: the follow-up read the rejected batch's DONEPROC: {next:?}"
                );
            }
        }
    }
}

/// An unexplained error flag on a prepared-batch DONE drops the stream on
/// every path. Session recovery follows the response end: the DONE that ended
/// it leaves the wire in sync, so recovery stays as it was; a DONEINPROC, MORE
/// or RPC_IN_BATCH leaves tokens unread, a desync, so recovery is disarmed.
/// Every path here rejects with no internal cleanup after the site (a failed
/// streaming `begin` retires on its own, so its rows are read through
/// `next_row`), and recovery is checked right after the rejection.
#[tokio::test]
async fn prepared_batch_unexplained_error_recovery_follows_the_response_end() {
    use tokio::io::AsyncReadExt;
    #[derive(Debug, Clone, Copy)]
    enum Read {
        Drain,
        DrainRows,
        BeginThenRows,
    }
    #[derive(Debug, Clone, Copy)]
    enum Kind {
        Done,
        DoneProc,
        DoneInProc,
    }
    for flag in [DoneStatus::ERROR, DoneStatus::SERVER_ERROR] {
        for kind in [Kind::Done, Kind::DoneProc, Kind::DoneInProc] {
            for bit in [
                DoneStatus::empty(),
                DoneStatus::MORE,
                DoneStatus::RPC_IN_BATCH,
            ] {
                for read in [Read::Drain, Read::DrainRows, Read::BeginThenRows] {
                    let case = format!("{flag:?} {kind:?} {bit:?} {read:?}");
                    let terminal = !matches!(kind, Kind::DoneInProc) && bit.is_empty();
                    let token_type = match kind {
                        Kind::Done => TokenType::Done,
                        Kind::DoneProc => TokenType::DoneProc,
                        Kind::DoneInProc => TokenType::DoneInProc,
                    };
                    let mut tokens = match read {
                        Read::Drain => Vec::new(),
                        Read::DrainRows | Read::BeginThenRows => {
                            [colmetadata_single_int_bytes("a"), row_int_bytes(1)].concat()
                        }
                    };
                    tokens.extend(tail_done_bytes(token_type, flag | bit));
                    if !terminal {
                        tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()));
                    }
                    let (mut client, mut peer) = transaction_client_over_live_peer(&tokens).await;
                    let statement_id = client.register_prepared_handle_for_test(42);
                    let rows = vec![Ok((0, Vec::new()))];

                    let failed = tokio::time::timeout(Duration::from_secs(5), async {
                        match read {
                            Read::Drain | Read::DrainRows => client
                                .execute_sp_execute_batch_for_test(statement_id, rows)
                                .await
                                .map(|_| ()),
                            Read::BeginThenRows => {
                                let mut statement = PreparedStatement::materialized_for_test(
                                    "SELECT @P1",
                                    statement_id,
                                );
                                client
                                    .begin_execute_prepared_batch(
                                        &mut statement,
                                        rows,
                                        &mut None,
                                        (),
                                    )
                                    .await
                                    .unwrap_or_else(|error| {
                                        panic!("{case}: begin failed: {error:?}")
                                    });
                                let first = client.next_row().await;
                                assert!(matches!(first, Ok(Some(_))), "{case}: {first:?}");
                                client.next_row().await.map(|_| ())
                            }
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("{case}: the rejected read hung"));
                    assert!(
                        matches!(&failed, Err(crate::error::Error::ProtocolError(m))
                            if m == "Server reported an error for a batched RPC without an ERROR token"),
                        "{case}: {failed:?}"
                    );
                    assert_eq!(
                        client.recovery_context.session_recovery_negotiated, terminal,
                        "{case}: session recovery after the rejection"
                    );
                    assert!(client.is_connection_dead(), "{case}");
                    let eof = tokio::time::timeout(
                        Duration::from_millis(500),
                        peer.read_to_end(&mut Vec::new()),
                    )
                    .await;
                    assert!(
                        matches!(eof, Ok(Ok(_))),
                        "{case}: the rejection left the stream open"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn prepared_batch_count_mismatch_drops_the_stream_before_a_followup_send() {
    use tokio::io::AsyncReadExt;
    #[derive(Debug, Clone, Copy)]
    enum Read {
        Drain,
        Begin,
        BeginThenRows,
    }
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Save,
        DtcAddress,
    }
    let row_set = || [colmetadata_single_int_bytes("a"), row_int_bytes(1)].concat();
    let done_proc = |status| tail_done_bytes(TokenType::DoneProc, status);
    let short_row_set = |kind, status| [row_set(), tail_done_bytes(kind, status)].concat();
    let cases: [(Read, usize, Vec<u8>, &str); 6] = [
        (
            Read::Drain,
            1,
            done_proc(DoneStatus::RPC_IN_BATCH),
            "Server returned more batched RPC results than were sent",
        ),
        (
            Read::Drain,
            1,
            done_proc(DoneStatus::MORE),
            "Batched RPC results ended without a final DONE",
        ),
        (
            Read::Begin,
            1,
            done_proc(DoneStatus::RPC_IN_BATCH),
            "Batched RPC continuation does not match the submitted parameter sets",
        ),
        (
            Read::Begin,
            1,
            done_proc(DoneStatus::MORE),
            "Batched RPC results ended without a final DONE",
        ),
        (
            Read::BeginThenRows,
            1,
            [row_set(), done_proc(DoneStatus::RPC_IN_BATCH)].concat(),
            "Batched RPC continuation does not match the submitted parameter sets",
        ),
        (
            Read::BeginThenRows,
            1,
            [row_set(), done_proc(DoneStatus::MORE)].concat(),
            "Batched RPC results ended without a final DONE",
        ),
    ];
    // Withholding the trailing DONEPROC leaves nothing buffered after the
    // rejection, so a row-read leg's `close_query` meets the dropped stream
    // instead of failing on the buffered token with its own protocol error.
    let followups = [
        (Next::Save, true),
        (Next::DtcAddress, true),
        (Next::Save, false),
        (Next::DtcAddress, false),
    ];
    for (read, sets, response, expected) in cases {
        for (next_request, trailer) in followups {
            if !trailer && !matches!(read, Read::BeginThenRows) {
                continue;
            }
            let case =
                format!("{read:?} sets={sets} {expected:?} {next_request:?} trailer={trailer}");
            let mut tokens = response.clone();
            if trailer {
                tokens.extend(done_proc(DoneStatus::empty()));
            }
            let (mut client, mut peer) = transaction_client_over_live_peer(&tokens).await;
            let statement_id = client.register_prepared_handle_for_test(42);
            let rows: Vec<_> = (0..sets).map(|set| Ok((set, Vec::new()))).collect();
            let mut statement =
                PreparedStatement::materialized_for_test("SELECT @P1", statement_id);

            let failed = tokio::time::timeout(Duration::from_secs(5), async {
                match read {
                    Read::Drain => client
                        .execute_sp_execute_batch_for_test(statement_id, rows)
                        .await
                        .map(|_| ()),
                    Read::Begin => client
                        .begin_execute_prepared_batch(&mut statement, rows, &mut None, ())
                        .await
                        .map(|_| ()),
                    Read::BeginThenRows => {
                        client
                            .begin_execute_prepared_batch(&mut statement, rows, &mut None, ())
                            .await
                            .unwrap_or_else(|error| panic!("{case}: begin failed: {error:?}"));
                        let first = client.next_row().await;
                        assert!(matches!(first, Ok(Some(_))), "{case}: {first:?}");
                        client.next_row().await.map(|_| ())
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{case}: the rejected read hung"));
            assert!(
                matches!(&failed, Err(crate::error::Error::ProtocolError(m)) if m == expected),
                "{case}: {failed:?}"
            );
            // Peer EOF right after the rejection, before the `close_query`
            // below. The Drain and BeginThenRows legs reach their reject site
            // with no internal cleanup after it, so each pins that site's own
            // abort. A Begin leg does not: `advance_prepared_batch` retires the
            // connection through `abandon_prepared_batch` before returning, so
            // it pins the public outcome only, and the BeginThenRows legs are
            // the ones that isolate the `observe_prepared_batch_done` aborts.
            let eof = tokio::time::timeout(
                Duration::from_millis(500),
                peer.read_to_end(&mut Vec::new()),
            )
            .await;
            assert!(
                matches!(eof, Ok(Ok(_))),
                "{case}: the rejection left the stream open"
            );
            assert!(
                !client.recovery_context.session_recovery_negotiated,
                "{case}: the protocol mismatch left session recovery armed"
            );
            if matches!(read, Read::BeginThenRows) {
                // A failed row read leaves the batch open; close it as a caller
                // would so the follow-up reaches the wire instead of the busy guard.
                let closed = tokio::time::timeout(Duration::from_secs(5), client.close_query())
                    .await
                    .unwrap_or_else(|_| panic!("{case}: close_query hung"));
                if trailer {
                    assert!(closed.is_err(), "{case}");
                } else {
                    assert!(
                        matches!(closed, Err(crate::error::Error::ConnectionClosed(_))),
                        "{case}: close_query did not meet the dropped stream: {closed:?}"
                    );
                }
                assert!(client.is_connection_dead(), "{case}");
                assert!(
                    !client.recovery_context.session_recovery_negotiated,
                    "{case}: close_query re-armed session recovery"
                );
            }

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
                "{case}: the follow-up read the rejected batch's final DONEPROC: {next:?}"
            );
        }
    }

    // Control: a row set whose DONE ends the response leaves nothing unread, so
    // the short reply is reported as incomplete and the connection stays usable.
    // The follow-up's reply is sent only after its request arrives, so it cannot
    // be satisfied by a token left over from the first response.
    for kind in [TokenType::Done, TokenType::DoneProc] {
        use tokio::io::AsyncWriteExt;
        let case = format!("terminal {kind:?}");
        let (mut client, mut peer) =
            transaction_client_over_live_peer(&short_row_set(kind, DoneStatus::empty())).await;
        let statement_id = client.register_prepared_handle_for_test(42);
        let rows = vec![Ok((0, Vec::new())), Ok((1, Vec::new()))];

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.execute_sp_execute_batch_for_test(statement_id, rows),
        )
        .await
        .unwrap_or_else(|_| panic!("{case}: the drain read past the terminal DONE"))
        .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert!(!result.complete, "{case}");
        assert_eq!(result.rows.len(), 1, "{case}");
        assert!(result.rows[0].has_result_set, "{case}");
        assert!(!client.is_connection_dead(), "{case}");

        // Only the follow-up's reply carries this INFO, so a leftover batch
        // token cannot satisfy the follow-up.
        let reply = TestPacketBuilder::new(PacketType::TabularResult)
            .append_bytes(&info_token_bytes(50_001, "follow-up reply"))
            .append_bytes(&done_proc(DoneStatus::empty()))
            .build();
        let server = tokio::spawn(async move {
            // Complete TDS messages received: packets whose status has EOM.
            let messages = |bytes: &[u8]| {
                let (mut count, mut at) = (0, 0);
                while at + 8 <= bytes.len() {
                    let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
                    if length < 8 || at + length > bytes.len() {
                        break;
                    }
                    count += usize::from(bytes[at + 1] & 0x01 == 0x01);
                    at += length;
                }
                count
            };
            let mut received = Vec::new();
            let mut buffer = [0u8; 512];
            // The batch request, then the follow-up's.
            while messages(&received) < 2 {
                let read = peer.read(&mut buffer).await.unwrap();
                assert_ne!(read, 0);
                received.extend_from_slice(&buffer[..read]);
            }
            peer.write_all(&reply).await.unwrap();
            peer
        });
        let next = tokio::time::timeout(
            Duration::from_secs(5),
            client.save_transaction("point".into()),
        )
        .await
        .unwrap_or_else(|_| panic!("{case}: follow-up hung"));
        assert!(next.is_ok(), "{case}: {next:?}");
        assert!(
            client.info_messages().iter().any(|m| m.number == 50_001),
            "{case}: the follow-up did not read its own reply"
        );
        let _peer = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap_or_else(|_| panic!("{case}: the peer never finished"))
            .unwrap_or_else(|error| panic!("{case}: the peer failed: {error:?}"));
    }
}

#[tokio::test]
async fn prepared_batch_drain_failure_drops_the_stream_before_a_followup_send() {
    use crate::token::parsers::common::test_utils::MockReader;
    use tokio::io::AsyncReadExt;
    #[derive(Debug, Clone, Copy)]
    enum At {
        TopLevel,
        InRowSet,
    }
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
    // Mid-response a well-formed one fails the drain's side effect and a
    // malformed value fails the token read, each with tokens still unread.
    let packet_size_change = |new_value: &str| {
        let body = [vec![4u8], b_varchar(new_value), b_varchar("4096")].concat();
        [
            vec![TokenType::EnvChange as u8],
            (body.len() as u16).to_le_bytes().to_vec(),
            body,
        ]
        .concat()
    };
    // Severity 20 marks the connection dead before the drain gives up.
    let mut fatal_error = error_token_bytes(4060, 20, "fatal");
    fatal_error[8] = 20;
    let final_done = tail_done_bytes(TokenType::DoneProc, DoneStatus::empty());

    for at in [At::TopLevel, At::InRowSet] {
        for (new_value, expected) in [
            ("8192", "packet_size change unexpected"),
            ("x", "Invalid new packet size"),
        ] {
            for fatal in [false, true] {
                for next_request in [Next::Save, Next::DtcAddress] {
                    let case = format!("{at:?} {expected:?} fatal={fatal} {next_request:?}");
                    let mut tokens = Vec::new();
                    if matches!(at, At::InRowSet) {
                        tokens.extend(colmetadata_single_int_bytes("a"));
                        tokens.extend(row_int_bytes(1));
                    }
                    if fatal {
                        tokens.extend_from_slice(&fatal_error);
                    }
                    tokens.extend(packet_size_change(new_value));
                    tokens.extend_from_slice(&final_done);
                    let (mut client, mut peer) = transaction_client_over_live_peer(&tokens).await;
                    let statement_id = client.register_prepared_handle_for_test(42);

                    let failed = tokio::time::timeout(
                        Duration::from_secs(5),
                        client.execute_sp_execute_batch_for_test(
                            statement_id,
                            vec![Ok((0, Vec::new()))],
                        ),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("{case}: the failed drain hung"));
                    assert!(
                        matches!(&failed, Err(crate::error::Error::ProtocolError(m)) if m == expected),
                        "{case}: {failed:?}"
                    );
                    assert!(client.is_connection_dead(), "{case}");
                    let eof = tokio::time::timeout(
                        Duration::from_millis(500),
                        peer.read_to_end(&mut Vec::new()),
                    )
                    .await;
                    assert!(
                        matches!(eof, Ok(Ok(_))),
                        "{case}: the failed drain left the stream open"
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
                        "{case}: the follow-up read the failed batch's final DONEPROC: {next:?}"
                    );
                }
            }
        }
    }
}

/// A peer that goes away between parameter sets is a lost transport, not a
/// desync: the drain drops the stream but leaves session recovery armed.
#[tokio::test]
async fn prepared_batch_drain_broken_connection_keeps_recovery_armed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tokens = tail_done_bytes(TokenType::DoneProc, DoneStatus::RPC_IN_BATCH);
    let (mut client, mut peer) = transaction_client_over_live_peer(&tokens).await;
    peer.shutdown().await.unwrap();
    let statement_id = client.register_prepared_handle_for_test(42);

    let failed = tokio::time::timeout(
        Duration::from_secs(5),
        client.execute_sp_execute_batch_for_test(
            statement_id,
            vec![Ok((0, Vec::new())), Ok((1, Vec::new()))],
        ),
    )
    .await
    .expect("the drain after the loss hung");
    assert!(
        matches!(failed, Err(crate::error::Error::ConnectionClosed(_))),
        "{failed:?}"
    );
    assert!(client.is_connection_dead());
    let eof = tokio::time::timeout(
        Duration::from_millis(500),
        peer.read_to_end(&mut Vec::new()),
    )
    .await;
    assert!(
        matches!(eof, Ok(Ok(_))),
        "the lost connection's stream was left open"
    );
    assert!(
        client.recovery_context.session_recovery_negotiated,
        "a lost transport disarmed session recovery"
    );
}

/// Every drain exit that fails the batch discards the per-set results, so the
/// warning counts the ERRORs filed under completed sets along with the failing
/// set's own, whichever exit fails it.
#[tokio::test]
async fn prepared_batch_drain_failure_counts_errors_from_completed_sets() {
    use crate::token::parsers::common::test_utils::MockReader;
    use tracing::instrument::WithSubscriber;
    #[derive(Debug, Clone, Copy)]
    enum Exit {
        // A token read or its side effect fails, at the top level or inside a
        // row set: a malformed packet-size ENVCHANGE fails the read, a
        // well-formed one the side effect.
        Failure { in_row_set: bool, rejected: bool },
        UnexplainedDoneProc,
        UnexplainedDoneInProc,
        UnexplainedRowSetEnd,
        MoreResultsThanSent,
        NoFinalDone,
    }
    let b_varchar = |value: &str| {
        let utf16 = MockReader::encode_utf16(value);
        [vec![(utf16.len() / 2) as u8], utf16].concat()
    };
    let packet_size_change = |new_value: &str| {
        let body = [vec![4u8], b_varchar(new_value), b_varchar("4096")].concat();
        [
            vec![TokenType::EnvChange as u8],
            (body.len() as u16).to_le_bytes().to_vec(),
            body,
        ]
        .concat()
    };
    const UNEXPLAINED: &str = "Server reported an error for a batched RPC without an ERROR token";
    let failures = [(false, false), (false, true), (true, false), (true, true)].map(
        |(in_row_set, rejected)| Exit::Failure {
            in_row_set,
            rejected,
        },
    );
    for exit in failures.into_iter().chain([
        Exit::UnexplainedDoneProc,
        Exit::UnexplainedDoneInProc,
        Exit::UnexplainedRowSetEnd,
        Exit::MoreResultsThanSent,
        Exit::NoFinalDone,
    ]) {
        // An unexplained DONE error is one with no ERROR in its own set.
        let current_errors: &[bool] = match exit {
            Exit::UnexplainedDoneProc
            | Exit::UnexplainedDoneInProc
            | Exit::UnexplainedRowSetEnd => &[false],
            _ => &[false, true],
        };
        for completed_error in [false, true] {
            for &current_error in current_errors {
                let case = format!(
                    "{exit:?} completed_error={completed_error} current_error={current_error}"
                );
                let mut tokens = Vec::new();
                if completed_error {
                    tokens.extend(error_token_bytes(50001, 16, "first set"));
                }
                let first_status = if completed_error {
                    DoneStatus::ERROR | DoneStatus::RPC_IN_BATCH
                } else {
                    DoneStatus::RPC_IN_BATCH
                };
                tokens.extend(tail_done_bytes(TokenType::DoneProc, first_status));
                // Inside a row set, the failing set's ERROR arrives after a
                // row, so the nested drain has to collect it.
                let in_row_set = matches!(
                    exit,
                    Exit::Failure {
                        in_row_set: true,
                        ..
                    }
                );
                let current_error_token = error_token_bytes(50002, 16, "second set");
                if current_error && !in_row_set {
                    tokens.extend_from_slice(&current_error_token);
                }
                let current_flag = if current_error {
                    DoneStatus::ERROR
                } else {
                    DoneStatus::empty()
                };
                let expected_message = match exit {
                    Exit::Failure {
                        in_row_set,
                        rejected,
                    } => {
                        if in_row_set {
                            tokens.extend(colmetadata_single_int_bytes("a"));
                            tokens.extend(row_int_bytes(1));
                            if current_error {
                                tokens.extend_from_slice(&current_error_token);
                            }
                        }
                        tokens.extend(packet_size_change(if rejected { "8192" } else { "x" }));
                        tokens.extend(tail_done_bytes(TokenType::DoneProc, current_flag));
                        if rejected {
                            "packet_size change unexpected"
                        } else {
                            "Invalid new packet size"
                        }
                    }
                    Exit::UnexplainedDoneProc => {
                        tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::ERROR));
                        UNEXPLAINED
                    }
                    Exit::UnexplainedDoneInProc => {
                        tokens.extend(tail_done_bytes(
                            TokenType::DoneInProc,
                            DoneStatus::ERROR | DoneStatus::MORE,
                        ));
                        tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()));
                        UNEXPLAINED
                    }
                    Exit::UnexplainedRowSetEnd => {
                        tokens.extend(colmetadata_single_int_bytes("a"));
                        tokens.extend(row_int_bytes(1));
                        tokens.extend(tail_done_bytes(
                            TokenType::Done,
                            DoneStatus::ERROR | DoneStatus::MORE,
                        ));
                        tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()));
                        UNEXPLAINED
                    }
                    Exit::MoreResultsThanSent => {
                        tokens.extend(tail_done_bytes(
                            TokenType::DoneProc,
                            current_flag | DoneStatus::RPC_IN_BATCH,
                        ));
                        tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()));
                        "Server returned more batched RPC results than were sent"
                    }
                    Exit::NoFinalDone => {
                        tokens.extend(tail_done_bytes(
                            TokenType::DoneProc,
                            current_flag | DoneStatus::MORE,
                        ));
                        tokens.extend(tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()));
                        "Batched RPC results ended without a final DONE"
                    }
                };
                let expected = usize::from(completed_error) + usize::from(current_error);
                let (mut client, _peer) = transaction_client_over_live_peer(&tokens).await;
                let statement_id = client.register_prepared_handle_for_test(42);

                let logs = tempfile::NamedTempFile::new().unwrap();
                let subscriber = tracing_subscriber::fmt()
                    .with_env_filter("off,mssql_tds=warn")
                    .without_time()
                    .with_ansi(false)
                    .with_writer(logs.reopen().unwrap())
                    .finish();
                let failed = tokio::time::timeout(
                    Duration::from_secs(5),
                    client.execute_sp_execute_batch_for_test(
                        statement_id,
                        vec![Ok((0, Vec::new())), Ok((1, Vec::new()))],
                    ),
                )
                .with_subscriber(subscriber)
                .await
                .unwrap_or_else(|_| panic!("{case}: the failed drain hung"));
                assert!(
                    matches!(&failed, Err(crate::error::Error::ProtocolError(m)) if m == expected_message),
                    "{case}: {failed:?}"
                );
                let logs = std::fs::read_to_string(logs.path()).unwrap();
                let warnings: Vec<_> = logs
                    .lines()
                    .filter(|line| line.contains("Discarding batched RPC errors"))
                    .collect();
                if expected == 0 {
                    assert!(warnings.is_empty(), "{case}: {logs}");
                } else {
                    assert_eq!(warnings.len(), 1, "{case}: {logs}");
                    assert!(
                        warnings[0].contains(&format!(
                            "Discarding batched RPC errors collected before the drain failed count={expected} "
                        )),
                        "{case}: {logs}"
                    );
                }
            }
        }
    }
}

/// The other side of the drain's retire: a cancellation whose ATTENTION the
/// server acknowledged leaves the wire in sync, so the drain returns the
/// cancellation and the connection stays usable with recovery armed.
#[tokio::test]
async fn prepared_batch_drain_settled_cancellation_keeps_the_connection() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
    use tokio_util::sync::CancellationToken;
    #[derive(Debug, Clone, Copy)]
    enum At {
        TopLevel,
        InRowSet,
    }
    /// Cancels once the client's read blocks after it has received `partial`
    /// bytes: the parser has used up the partial response and waits on the
    /// wire at the site under test. A timer could cancel before the tokens are
    /// parsed, and a pre-cancelled read takes the ATTENTION path at the top
    /// level with them still buffered.
    struct CancelWhenBlocked {
        inner: tokio::io::DuplexStream,
        cancel: CancellationToken,
        partial: usize,
        delivered: usize,
    }
    impl AsyncRead for CancelWhenBlocked {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let before = buf.filled().len();
            let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
            match polled {
                Poll::Ready(Ok(())) => this.delivered += buf.filled().len() - before,
                Poll::Pending if this.delivered == this.partial => this.cancel.cancel(),
                _ => {}
            }
            polled
        }
    }
    impl AsyncWrite for CancelWhenBlocked {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
        }
        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.get_mut().inner).poll_flush(cx)
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
        }
    }
    impl Stream for CancelWhenBlocked {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }
    // Complete TDS messages received: packets whose status has EOM.
    let messages = |bytes: &[u8]| {
        let (mut count, mut at) = (0, 0);
        while at + 8 <= bytes.len() {
            let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
            if length < 8 || at + length > bytes.len() {
                break;
            }
            count += usize::from(bytes[at + 1] & 0x01 == 0x01);
            at += length;
        }
        count
    };
    for at in [At::TopLevel, At::InRowSet] {
        let case = format!("{at:?}");
        // The response stops mid-message: past an INFO at the top level, or
        // inside a row set, so the drain is waiting on the wire when cancelled.
        let partial = match at {
            At::TopLevel => info_token_bytes(50_000, "before"),
            At::InRowSet => [colmetadata_single_int_bytes("a"), row_int_bytes(1)].concat(),
        };
        let first = TestPacketBuilder::new(PacketType::TabularResult)
            .continuation()
            .append_bytes(&partial)
            .build();
        let cancel = CancelHandle::new();
        let (client_side, mut peer) = tokio::io::duplex(8192);
        let transport =
            crate::test_packet_support::build_transport_over(Box::new(CancelWhenBlocked {
                inner: client_side,
                cancel: cancel.cancel_token.clone(),
                partial: first.len(),
                delivered: 0,
            }));
        let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
        client.recovery_context.session_recovery_negotiated = true;
        let statement_id = client.register_prepared_handle_for_test(42);

        let server = tokio::spawn(async move {
            let mut received = Vec::new();
            let mut buffer = [0u8; 512];
            let mut read_until =
                async |peer: &mut tokio::io::DuplexStream, received: &mut Vec<u8>, count: usize| {
                    while messages(received) < count {
                        let read = peer.read(&mut buffer).await.unwrap();
                        assert_ne!(read, 0);
                        received.extend_from_slice(&buffer[..read]);
                    }
                };
            read_until(&mut peer, &mut received, 1).await;
            peer.write_all(&first).await.unwrap();
            // The ATTENTION, then its acknowledgement ends the response.
            read_until(&mut peer, &mut received, 2).await;
            assert!(
                received.ends_with(&crate::test_packet_support::ATTENTION_PACKET),
                "the second message was not an ATTENTION: {received:02x?}"
            );
            let ack = TestPacketBuilder::new(PacketType::TabularResult)
                .append_bytes(&tail_done_bytes(TokenType::Done, DoneStatus::ATTN))
                .build();
            peer.write_all(&ack).await.unwrap();
            // The follow-up gets a reply only it can claim.
            read_until(&mut peer, &mut received, 3).await;
            let reply = TestPacketBuilder::new(PacketType::TabularResult)
                .append_bytes(&info_token_bytes(50_001, "follow-up reply"))
                .append_bytes(&tail_done_bytes(TokenType::DoneProc, DoneStatus::empty()))
                .build();
            peer.write_all(&reply).await.unwrap();
            peer
        });

        let failed = tokio::time::timeout(
            Duration::from_secs(5),
            client.execute_sp_execute_batch(
                statement_id,
                vec![Ok((0, Vec::new()))],
                ExecuteOptions::new().cancel(&cancel),
                false,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("{case}: the cancelled drain hung"));
        assert!(
            matches!(failed, Err(crate::error::Error::OperationCancelledError(_))),
            "{case}: {failed:?}"
        );
        assert!(!client.is_connection_dead(), "{case}");
        assert!(
            client.recovery_context.session_recovery_negotiated,
            "{case}: a settled cancellation disarmed session recovery"
        );

        let next = tokio::time::timeout(
            Duration::from_secs(5),
            client.save_transaction("point".into()),
        )
        .await
        .unwrap_or_else(|_| panic!("{case}: follow-up hung"));
        assert!(next.is_ok(), "{case}: {next:?}");
        assert!(
            client.info_messages().iter().any(|m| m.number == 50_001),
            "{case}: the follow-up did not read its own reply"
        );
        let _peer = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap_or_else(|_| panic!("{case}: the peer never finished"))
            .unwrap_or_else(|error| panic!("{case}: the peer failed: {error:?}"));
    }
}

#[tokio::test]
async fn prepared_batch_reports_a_short_reply_with_no_error_to_explain_it() {
    // Two commands sent, one reported, and the stream ends cleanly with no
    // server error. The shortfall is carried on `complete` so the ODBC
    // layer can report it while keeping the set the server did report.
    let tokens = vec![batch_done_in_proc(1), batch_done_proc(false, false)];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let rows = vec![Ok((0, Vec::new())), Ok((1, Vec::new()))];

    let result = client
        .execute_sp_execute_batch_for_test(statement_id, rows)
        .await
        .expect("a short batch is reported, not rejected");
    assert!(!result.complete, "one of two commands reported");
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].row_index, 0);
    assert!(
        !client.is_connection_dead(),
        "the stream ended at a final DONE, so the socket is still usable"
    );
}

/// A row set ending at the response's final DONEPROC with sets outstanding
/// is the same short reply as above, not a desynchronized socket.
#[tokio::test]
async fn prepared_batch_reports_a_short_reply_ending_in_a_row_set() {
    let tokens = vec![empty_col_metadata(), batch_done_proc(false, false)];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let rows = vec![Ok((0, Vec::new())), Ok((1, Vec::new()))];

    let result = client
        .execute_sp_execute_batch_for_test(statement_id, rows)
        .await
        .expect("a short batch is reported, not rejected");
    assert!(!result.complete, "one of two commands reported");
    let sets: Vec<_> = result
        .rows
        .iter()
        .map(|row| (row.row_index, row.has_result_set))
        .collect();
    assert_eq!(sets, [(0, true)]);
    assert!(!client.is_connection_dead());
    assert!(!client.has_open_batch());
}

#[tokio::test]
async fn prepared_batch_reports_instead_of_silently_discarding_result_sets() {
    let tokens = vec![
        empty_col_metadata(),
        Tokens::Done(DoneToken {
            status: DoneStatus::MORE,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
        batch_done_proc(false, false),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);

    let result = client
        .execute_sp_execute_batch_for_test(statement_id, vec![Ok((4, Vec::new()))])
        .await
        .expect("row-returning RPC should be drained and reported");
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].row_index, 4);
    assert!(result.rows[0].has_result_set);
}

/// A row set ending in a DONEINPROC with MORE clear ends its statement, not
/// its RPC (MS-TDS 2.2.7.7): the RPC's DONEPROC still decides the set.
#[tokio::test]
async fn prepared_batch_drain_reads_past_a_row_set_done_in_proc_without_more() {
    let statement_done = || {
        Tokens::DoneInProc(DoneToken {
            status: DoneStatus::empty(),
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        })
    };
    let rpc_done = |status| {
        Tokens::DoneProc(DoneToken {
            status,
            cur_cmd: CurrentCommand::None,
            row_count: 7,
        })
    };
    let tokens = vec![
        empty_col_metadata(),
        statement_done(),
        Tokens::ReturnStatus(crate::token::tokens::ReturnStatusToken { value: 0 }),
        rpc_done(DoneStatus::RPC_IN_BATCH),
        empty_col_metadata(),
        statement_done(),
        rpc_done(DoneStatus::COUNT),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);

    let result = client
        .execute_sp_execute_batch_for_test(
            statement_id,
            vec![Ok((0, Vec::new())), Ok((1, Vec::new()))],
        )
        .await
        .expect("each RPC's DONEPROC reports its set");
    assert!(result.complete);
    let sets: Vec<_> = result
        .rows
        .iter()
        .map(|row| (row.row_index, row.has_result_set, row.rows_affected))
        .collect();
    assert_eq!(sets, [(0, true, None), (1, true, Some(7))]);
    assert!(!client.is_connection_dead());
}

/// DONE_RPCINBATCH, not MORE, says another RPC follows: a DONEPROC carrying
/// both, whether it ends a row set or arrives on its own, files its parameter
/// set and moves to the next one rather than reading the next RPC's tokens
/// into it.
#[tokio::test]
async fn prepared_batch_drain_advances_at_a_done_proc_with_more_and_rpc_in_batch() {
    let rpc_done = |status, row_count| {
        Tokens::DoneProc(DoneToken {
            status,
            cur_cmd: CurrentCommand::Insert,
            row_count,
        })
    };
    let next_rpc = DoneStatus::MORE | DoneStatus::COUNT | DoneStatus::RPC_IN_BATCH;
    let tokens = vec![
        empty_col_metadata(),
        rpc_done(next_rpc, 1),
        rpc_done(next_rpc, 2),
        empty_col_metadata(),
        rpc_done(DoneStatus::COUNT, 3),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);

    let result = client
        .execute_sp_execute_batch_for_test(
            statement_id,
            vec![
                Ok((0, Vec::new())),
                Ok((1, Vec::new())),
                Ok((2, Vec::new())),
            ],
        )
        .await
        .expect("each RPC's DONEPROC reports its set");
    assert!(result.complete);
    let sets: Vec<_> = result
        .rows
        .iter()
        .map(|row| (row.row_index, row.has_result_set, row.rows_affected))
        .collect();
    assert_eq!(
        sets,
        [(0, true, Some(1)), (1, false, Some(2)), (2, true, Some(3))]
    );
    assert!(!client.is_connection_dead());
}

/// Row-returning DML (`INSERT ... OUTPUT`) ends its row set with a counted
/// DONEINPROC. The drained batch counts it, as `observe_prepared_batch_done`
/// does on the row-preserving path, and keeps a SELECT row set uncounted.
#[tokio::test]
async fn prepared_batch_drain_counts_a_row_set_done_in_proc_from_dml() {
    let in_proc = |cur_cmd, row_count| {
        Tokens::DoneInProc(DoneToken {
            status: DoneStatus::MORE | DoneStatus::COUNT,
            cur_cmd,
            row_count,
        })
    };
    let rpc_done = |status| {
        Tokens::DoneProc(DoneToken {
            status,
            cur_cmd: CurrentCommand::None,
            row_count: 0,
        })
    };
    let tokens = vec![
        empty_col_metadata(),
        in_proc(CurrentCommand::Insert, 2),
        rpc_done(DoneStatus::MORE | DoneStatus::RPC_IN_BATCH),
        empty_col_metadata(),
        in_proc(CurrentCommand::Select, 5),
        rpc_done(DoneStatus::empty()),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);

    let result = client
        .execute_sp_execute_batch_for_test(
            statement_id,
            vec![Ok((0, Vec::new())), Ok((1, Vec::new()))],
        )
        .await
        .unwrap();

    assert!(result.complete);
    let sets: Vec<_> = result
        .rows
        .iter()
        .map(|row| (row.row_index, row.has_result_set, row.rows_affected))
        .collect();
    assert_eq!(sets, [(0, true, Some(2)), (1, true, None)]);
    assert!(!client.is_connection_dead());
}

#[tokio::test]
async fn prepared_batch_rejects_forced_encryption_before_writing() {
    let (mut client, sent) = create_capturing_client(Vec::new());
    let statement_id = client.register_prepared_handle_for_test(42);
    let forced = RpcParameter::new(
        Some("@P1".into()),
        StatusFlags::NONE,
        SqlType::Int(Some(1)),
    )
    .with_force_column_encryption(true);

    let error = client
        .execute_sp_execute_batch_for_test(statement_id, vec![Ok((0, vec![forced]))])
        .await
        .expect_err("forced encryption is unsupported on the batch fast path");
    assert!(matches!(&error, UsageError(message) if message.contains("ForceColumnEncryption")));
    assert!(sent.lock().unwrap().is_empty());
}

/// `@P65536` has no `ParameterName::Numbered`; reject it before writing
/// anything, including the `sp_unprepare` of a pending orphan, which stays
/// with the caller.
#[tokio::test]
async fn prepared_batch_rejects_out_of_range_numbered_name_before_writing() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
    let orphan_id = client.register_prepared_handle_for_test(77);
    let mut orphan = Some(orphan_id);
    let params = vec![RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(1))); 65_536];
    let mut statement = PreparedStatement::new("SELECT 1".to_string());

    let error = client
        .execute_prepared_batch(&mut statement, vec![Ok((0, params))], &mut orphan, ())
        .await
        .expect_err("@P65536 cannot be named");
    assert!(matches!(&error, UsageError(message) if message.contains("65536")));
    assert_eq!(orphan, Some(orphan_id));
    assert!(sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn prepared_batch_rejects_float16_without_negotiated_vector_v2() {
    use crate::datatypes::sqldatatypes::VectorBaseType;

    let float16 = || {
        RpcParameter::new(
            Some("@v".into()),
            StatusFlags::BY_REF_VALUE,
            SqlType::Vector(None, 2, VectorBaseType::Float16),
        )
    };
    let int = || RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(1)));

    for ack in [Some((1, true)), None] {
        // Reused handle: the first (and only) row carries the float16 value.
        let (mut client, sent) = create_capturing_client(Vec::new());
        set_vector_ack(&mut client, ack);
        let statement_id = client.register_prepared_handle_for_test(42);
        let error = client
            .execute_sp_execute_batch_for_test(statement_id, vec![Ok((0, vec![float16()]))])
            .await
            .expect_err("float16 needs negotiated vector version 2");
        assert!(
            matches!(&error, crate::error::Error::VectorVersionUnsupported { operation: crate::error::VectorOperation::Parameters, .. }),
            "{ack:?}"
        );
        assert!(sent.lock().unwrap().is_empty(), "{ack:?}");

        // Fresh batch: a later row carries the float16 value.
        let (mut client, _) = create_capturing_client(Vec::new());
        set_vector_ack(&mut client, ack);
        let statement_id = client.register_prepared_handle_for_test(42);
        let rows = vec![Ok((0, vec![int()])), Ok((1, vec![float16()]))];
        let error = client
            .execute_sp_execute_batch_for_test(statement_id, rows)
            .await
            .expect_err("a later float16 row must be rejected too");
        assert!(
            matches!(&error, crate::error::Error::VectorVersionUnsupported { operation: crate::error::VectorOperation::Parameters, .. }),
            "{ack:?}"
        );
    }
}

#[tokio::test]
async fn prepared_batch_streams_result_sets_and_reports_completed_indices() {
    let tokens = vec![
        empty_col_metadata(),
        batch_done_in_proc(1),
        batch_done_proc(true, false),
        empty_col_metadata(),
        batch_done_in_proc(1),
        batch_done_proc(false, false),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
    let first = client
        .begin_execute_prepared_batch(
            &mut statement,
            vec![Ok((2, Vec::new())), Ok((5, Vec::new()))],
            &mut None,
            (),
        )
        .await
        .unwrap();
    assert!(first.rows.is_empty());
    assert!(!first.complete);
    assert!(client.on_rows());
    assert_eq!(client.current_parameter_set(), Some(2));
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    let first = client.take_prepared_batch_results().unwrap();
    assert_eq!(first.rows.len(), 1);
    assert_eq!(first.rows[0].row_index, 2);
    assert!(first.rows[0].has_result_set);
    assert!(first.rows[0].errors.is_empty());
    assert_eq!(first.total_rows_affected(), Some(1));
    assert!(!first.complete);
    assert_eq!(client.current_parameter_set(), Some(5));
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
    let last = client.take_prepared_batch_results().unwrap();
    assert_eq!(last.rows.len(), 1);
    assert_eq!(last.rows[0].row_index, 5);
    assert!(last.complete);
    assert!(!client.has_open_batch());
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
}

#[tokio::test]
async fn prepared_batch_close_drains_unread_sets_without_losing_status() {
    let tokens = vec![
        empty_col_metadata(),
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
            vec![Ok((0, Vec::new())), Ok((1, Vec::new()))],
            &mut None,
            (),
        )
        .await
        .unwrap();
    client.close_query().await.unwrap();
    let result = client.take_prepared_batch_results().unwrap();
    assert_eq!(result.rows.len(), 2);
    assert!(result.complete);
    assert!(
        result
            .rows
            .iter()
            .all(|row| row.has_result_set && row.errors.is_empty())
    );
    assert!(!client.has_open_batch());
    assert!(!client.is_connection_dead());
}

/// Interrupting a parameter set's trailer read follows the RPC terminator's
/// rule: an unacknowledged ATTENTION disarms recovery so the retired
/// connection is not transparently reopened.
#[tokio::test]
async fn prepared_batch_trailer_disarms_recovery_when_attention_cleanup_fails() {
    let tokens = vec![
        empty_col_metadata(),
        batch_done_in_proc(1),
        batch_done_proc(true, false),
        empty_col_metadata(),
        batch_done_proc(false, false),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
    client
        .begin_execute_prepared_batch(
            &mut statement,
            vec![Ok((0, Vec::new())), Ok((1, Vec::new()))],
            &mut None,
            (),
        )
        .await
        .unwrap();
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
    assert!(!client.has_prepared_batch());
}

/// AB#49495: an exhausted row set settles its RPC's RETURNSTATUS and DONE,
/// completing that set without consuming the next set's results.
#[tokio::test]
async fn prepared_batch_row_trailer_completes_its_set_without_reading_the_next() {
    let status = || Tokens::ReturnStatus(crate::token::tokens::ReturnStatusToken { value: 0 });
    let tokens = vec![
        empty_col_metadata(),
        batch_done_in_proc(1),
        status(),
        batch_done_proc(true, false),
        empty_col_metadata(),
        batch_done_in_proc(1),
        status(),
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
    let indices = |result: PreparedBatchResult| {
        result
            .rows
            .iter()
            .map(|row| row.row_index)
            .collect::<Vec<_>>()
    };

    assert!(!client.peek_past_current_row().await.unwrap());
    assert!(!client.complete_current_result().await.unwrap());
    let first = client.take_prepared_batch_results().unwrap();
    assert!(!first.complete);
    assert_eq!(indices(first), [2]);
    assert_eq!(client.current_parameter_set(), Some(5));
    assert!(client.has_open_batch());

    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    assert!(
        client
            .take_prepared_batch_results()
            .unwrap()
            .rows
            .is_empty()
    );
    assert!(!client.peek_past_current_row().await.unwrap());
    assert!(client.complete_current_result().await.unwrap());
    let last = client.take_prepared_batch_results().unwrap();
    assert!(last.complete);
    assert_eq!(indices(last), [5]);
    assert!(!client.has_open_batch());
}

/// A token other than RETURNSTATUS or the RPC's DONE stays unread for
/// navigation, which completes the set when it reaches that DONE.
#[tokio::test]
async fn prepared_batch_row_trailer_parks_other_tokens_for_advance() {
    let tokens = vec![
        empty_col_metadata(),
        batch_done_in_proc(1),
        info_token(50000, 10, "after the rows"),
        batch_done_proc(true, false),
        empty_col_metadata(),
        batch_done_proc(false, false),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
    client
        .begin_execute_prepared_batch(
            &mut statement,
            vec![Ok((0, Vec::new())), Ok((1, Vec::new()))],
            &mut None,
            (),
        )
        .await
        .unwrap();

    assert!(!client.peek_past_current_row().await.unwrap());
    assert!(!client.complete_current_result().await.unwrap());
    assert!(
        client
            .take_prepared_batch_results()
            .unwrap()
            .rows
            .is_empty()
    );
    assert_eq!(client.current_parameter_set(), Some(0));
    assert!(client.info_messages().is_empty());

    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    let first = client.take_prepared_batch_results().unwrap();
    assert_eq!(first.rows.len(), 1);
    assert_eq!(first.rows[0].row_index, 0);
    assert_eq!(client.info_messages()[0].message, "after the rows");
}

/// msodbcsql's statement close flushes a fully received response without
/// ATTENTION and reports none of the tail's messages or errors.
#[tokio::test]
async fn abandon_query_discards_a_received_tail_without_attention() {
    let mut transport = TestTransport::with_tokens(vec![
        info_token(50000, 10, "before close"),
        empty_col_metadata(),
        done_count(CurrentCommand::Select, 0, true),
        info_token(50000, 10, "tail message"),
        Tokens::Error(crate::token::tokens::ErrorToken {
            number: 50000,
            state: 1,
            severity: 16,
            message: "tail error".to_string(),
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
    transport.response_complete = true;
    let attentions = Arc::clone(&transport.attentions);
    let mut client = create_test_client_with_transport(transport);
    assert_eq!(
        client.execute("SELECT 1".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );

    client.abandon_query(1).await.unwrap();

    assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
    let messages: Vec<_> = client
        .info_messages()
        .iter()
        .map(|message| message.message.as_str())
        .collect();
    assert_eq!(messages, ["before close"]);
    assert!(!client.has_open_batch());
    assert!(!client.transport.connection_known_dead());
}

/// Like the ATTENTION path, the local discard does not decrypt an
/// encrypted output it throws away, so a missing key cannot fail close.
#[tokio::test]
async fn abandon_query_discards_an_encrypted_output_without_decrypting() {
    let mut transport = TestTransport::with_tokens(vec![
        empty_col_metadata(),
        done_count(CurrentCommand::Select, 0, true),
        Tokens::ReturnValue(ae_return_value_token(
            "@out",
            ColumnValues::Bytes(vec![1, 2, 3]),
            Some(ae_crypto_metadata()),
        )),
        Tokens::DoneProc(DoneToken {
            status: DoneStatus::FINAL,
            cur_cmd: CurrentCommand::None,
            row_count: 0,
        }),
    ]);
    transport.response_complete = true;
    let mut client = create_test_client_with_transport(transport);
    assert_eq!(
        client.execute("SELECT 1".to_string(), ()).await.unwrap(),
        StatementResult::Rows
    );
    client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;

    client.abandon_query(1).await.unwrap();

    assert!(!client.has_open_batch());
    assert!(client.return_values.is_empty());
    assert!(!client.discarding_response);
    assert!(!client.transport.connection_known_dead());
}

/// A prepared batch abandoned by close reports no completions for the sets
/// it discarded.
#[tokio::test]
async fn abandon_query_discards_unreported_parameter_set_completions() {
    let mut transport = TestTransport::with_tokens(vec![
        empty_col_metadata(),
        batch_done_in_proc(1),
        batch_done_proc(true, false),
        empty_col_metadata(),
        batch_done_in_proc(1),
        batch_done_proc(false, false),
    ]);
    transport.response_complete = true;
    let mut client = create_test_client_with_transport(transport);
    let statement_id = client.register_prepared_handle_for_test(42);
    let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
    client
        .begin_execute_prepared_batch(
            &mut statement,
            vec![Ok((0, Vec::new())), Ok((1, Vec::new()))],
            &mut None,
            (),
        )
        .await
        .unwrap();
    client.abandon_query(1).await.unwrap();
    assert!(!client.has_prepared_batch());
    assert!(client.take_prepared_batch_results().is_none());
    assert!(!client.has_open_batch());
}

#[tokio::test]
async fn prepared_batch_failed_resume_retires_the_unread_stream() {
    let tokens = vec![empty_col_metadata(), batch_done_proc(true, false)];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
    client
        .begin_execute_prepared_batch(&mut statement, vec![Ok((0, Vec::new()))], &mut None, ())
        .await
        .unwrap();
    assert!(matches!(
        client.advance().await,
        Err(crate::error::Error::ProtocolError(_))
    ));
    assert!(!client.has_open_batch());
    assert!(!client.on_rows());
    assert!(client.is_connection_dead());
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
}

#[tokio::test]
async fn prepared_batch_row_doneproc_keeps_completion_available_to_advance() {
    let tokens = vec![empty_col_metadata(), batch_done_proc(false, false)];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
    client
        .begin_execute_prepared_batch(&mut statement, vec![Ok((0, Vec::new()))], &mut None, ())
        .await
        .unwrap();
    client.drain_rows().await.unwrap();
    assert!(client.has_open_batch());
    assert_eq!(client.advance().await.unwrap(), StatementResult::End);
    let result = client.take_prepared_batch_results().unwrap();
    assert!(result.complete);
    assert_eq!(result.rows.len(), 1);
    assert!(result.rows[0].has_result_set);
}

#[tokio::test]
async fn prepared_batch_streaming_rejects_invalid_completion_tokens() {
    for done in [
        batch_done_proc(false, true),
        Tokens::DoneProc(DoneToken {
            status: DoneStatus::SERVER_ERROR,
            cur_cmd: CurrentCommand::None,
            row_count: 0,
        }),
        batch_done_proc(true, false),
        Tokens::DoneProc(DoneToken {
            status: DoneStatus::MORE,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        }),
    ] {
        let (mut client, _) = create_capturing_client(vec![done]);
        let statement_id = client.register_prepared_handle_for_test(42);
        let mut statement =
            PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
        let result = client
            .begin_execute_prepared_batch(
                &mut statement,
                vec![Ok((0, Vec::new()))],
                &mut None,
                (),
            )
            .await;
        assert!(matches!(result, Err(crate::error::Error::ProtocolError(_))));
        assert!(client.is_connection_dead());
        assert!(!client.has_open_batch());
    }
}

#[tokio::test]
async fn prepared_batch_streaming_preserves_an_error_after_metadata() {
    let tokens = vec![
        empty_col_metadata(),
        Tokens::Error(crate::token::tokens::ErrorToken {
            number: 2627,
            state: 1,
            severity: 14,
            message: "duplicate key".to_string(),
            server_name: "test-server".to_string(),
            proc_name: String::new(),
            line_number: 1,
        }),
        batch_done_proc(true, true),
        empty_col_metadata(),
        batch_done_proc(false, false),
    ];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", statement_id);
    client
        .begin_execute_prepared_batch(
            &mut statement,
            vec![Ok((0, Vec::new())), Ok((1, Vec::new()))],
            &mut None,
            (),
        )
        .await
        .unwrap();
    assert_eq!(client.advance().await.unwrap(), StatementResult::Rows);
    let first = client.take_prepared_batch_results().unwrap();
    assert_eq!(first.rows.len(), 1);
    assert!(first.rows[0].has_result_set);
    assert_eq!(first.rows[0].errors[0].number, 2627);
    client.close_query().await.unwrap();
    let last = client.take_prepared_batch_results().unwrap();
    assert!(last.complete);
    assert!(last.rows[0].errors.is_empty());
    assert!(!client.is_connection_dead());
}

#[tokio::test]
async fn prepared_batch_deducts_send_time_from_response_budget() {
    let tokens = vec![batch_done_in_proc(1), batch_done_proc(false, false)];
    let (mut client, observed) = create_timeout_observing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);
    let mut statement =
        PreparedStatement::materialized_for_test("INSERT INTO t VALUES (@P1)", statement_id);
    let mut orphaned = None;
    let row = Ok((
        0,
        vec![RpcParameter::new(
            Some("@P1".into()),
            StatusFlags::NONE,
            SqlType::Int(Some(1)),
        )],
    ));

    client
        .execute_prepared_batch(
            &mut statement,
            vec![row],
            &mut orphaned,
            ExecuteOptions::new().timeout_secs(1),
        )
        .await
        .expect("batch should complete against scripted response");
    let observed = observed.lock().unwrap();
    let response_budget = observed[0].expect("finite timeout should reach the reader");
    assert!(
        response_budget < Duration::from_secs(1),
        "serialization/send time must be charged before response reads"
    );
}

#[tokio::test]
async fn prepared_batch_preserves_unavailable_row_count() {
    let tokens = vec![batch_done_proc(false, false)];
    let (mut client, _) = create_capturing_client(tokens);
    let statement_id = client.register_prepared_handle_for_test(42);

    let result = client
        .execute_sp_execute_batch_for_test(statement_id, vec![Ok((0, Vec::new()))])
        .await
        .expect("batch without DONE_COUNT should still succeed");
    assert_eq!(result.total_rows_affected(), None);
    assert_eq!(client.last_rows_affected(), -1);
}

// ── Streamed (data-at-execution) PLP parameter write ──

/// Reassembles the TDS packet stream captured by the mock transport into the
/// original contiguous request payload, stripping each 8-byte packet header.
fn reassemble_sent(sent: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut off = 0;
    while off < sent.len() {
        let packet_len = u16::from_be_bytes([sent[off + 2], sent[off + 3]]) as usize;
        out.extend_from_slice(&sent[off + 8..off + packet_len]);
        off += packet_len;
    }
    out
}

/// The 8-byte little-endian `PLP_UNKNOWN_LEN` sentinel that opens every
/// unknown-length PLP value on the wire.
const PLP_UNKNOWN_LEN_BYTES: [u8; 8] = [0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
/// The 4-byte PLP terminator (a zero-length chunk header) that closes a value.
const PLP_TERMINATOR_BYTES: [u8; 4] = [0x00, 0x00, 0x00, 0x00];
/// The 8-byte little-endian `PLP_NULL` sentinel: a MAX-type value that is SQL
/// NULL. No chunks or terminator follow it.
const PLP_NULL_BYTES: [u8; 8] = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];

/// Index of the last occurrence of `needle` in `haystack`, if any.
fn find_last(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .rev()
        .find(|&i| &haystack[i..i + needle.len()] == needle)
}

/// A data-at-execution `varbinary(max)` parameter template named `name`.
/// varbinary keeps chunk bytes raw (no encoding), so tests can assert the
/// exact wire bytes they streamed.
fn streamed_varbinary(name: &str) -> RpcParameter {
    RpcParameter::data_at_exec(
        Some(name.into()),
        StatusFlags::NONE,
        StreamedSqlType::VarBinaryMax,
    )
}

fn streamed_xml(name: &str) -> RpcParameter {
    RpcParameter::data_at_exec(
        Some(name.into()),
        StatusFlags::NONE,
        StreamedSqlType::Xml,
    )
}

#[test]
fn streamed_udt_metadata_is_validated_before_the_rpc_opens() {
    use crate::datatypes::sql_udt::UdtTypeName;

    let param = RpcParameter::data_at_exec(
        Some("@v".into()),
        StatusFlags::NONE,
        StreamedSqlType::Udt(UdtTypeName::new(None, None, "x".repeat(256))),
    );

    let error =
        TdsClient::split_and_validate_streamed_params(vec![param], &SqlCollation::default())
            .unwrap_err();
    assert!(matches!(error, Error::UsageError(_)));
}

/// A single streamed chunk is framed as `[u32 len][bytes]` and the value is
/// then closed with the PLP terminator.
#[tokio::test]
async fn streamed_write_single_chunk_frames_value_and_terminator() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

    let status = client
        .begin_sp_executesql(
            "INSERT INTO t(v) VALUES (@v)".to_string(),
            vec![streamed_varbinary("@v")],
            (),
        )
        .await
        .unwrap();
    assert!(
        matches!(&status, StreamedParamStatus::NeedData { param_name } if param_name == "@v")
    );

    let chunk = [0xAAu8; 6];
    client.write_streamed_chunk(&chunk).await.unwrap();
    let status = client.end_streamed_param().await.unwrap();
    assert!(matches!(
        status,
        StreamedParamStatus::Complete(
            StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
        )
    ));

    let payload = reassemble_sent(&sent.lock().unwrap());
    let pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).expect("value opener present");
    let after = &payload[pos + PLP_UNKNOWN_LEN_BYTES.len()..];

    let mut expected = Vec::new();
    expected.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
    expected.extend_from_slice(&chunk);
    expected.extend_from_slice(&PLP_TERMINATOR_BYTES);
    assert_eq!(after, expected.as_slice());

    // The lifecycle is complete: no streamed write remains parked.
    assert!(matches!(
        client.streamed_write_state,
        StreamedWriteState::Idle
    ));
}

#[tokio::test]
async fn streamed_xml_adds_bom_before_payload() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

    client
        .begin_sp_executesql("SELECT @v".to_string(), vec![streamed_xml("@v")], ())
        .await
        .unwrap();
    client
        .write_streamed_chunk(&[b'<', 0, b'r', 0])
        .await
        .unwrap();
    client.end_streamed_param().await.unwrap();

    let payload = reassemble_sent(&sent.lock().unwrap());
    let pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&2u32.to_le_bytes());
    expected.extend_from_slice(&[0xFF, 0xFE]);
    expected.extend_from_slice(&2u32.to_le_bytes());
    expected.extend_from_slice(&[b'<', 0]);
    expected.extend_from_slice(&2u32.to_le_bytes());
    expected.extend_from_slice(&[b'r', 0]);
    expected.extend_from_slice(&PLP_TERMINATOR_BYTES);
    assert_eq!(
        &payload[pos + PLP_UNKNOWN_LEN_BYTES.len()..],
        expected.as_slice()
    );
}

#[tokio::test]
async fn streamed_xml_preserves_one_bom_across_later_chunks() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

    client
        .begin_sp_executesql("SELECT @v".to_string(), vec![streamed_xml("@v")], ())
        .await
        .unwrap();
    client.write_streamed_chunk(&[0xFF]).await.unwrap();
    client.write_streamed_chunk(&[0xFE, b'<', 0]).await.unwrap();
    client.write_streamed_chunk(&[b'r', 0]).await.unwrap();
    client.end_streamed_param().await.unwrap();

    let payload = reassemble_sent(&sent.lock().unwrap());
    let pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&2u32.to_le_bytes());
    expected.extend_from_slice(&[0xFF, 0xFE]);
    expected.extend_from_slice(&2u32.to_le_bytes());
    expected.extend_from_slice(&[b'<', 0]);
    expected.extend_from_slice(&2u32.to_le_bytes());
    expected.extend_from_slice(&[b'r', 0]);
    expected.extend_from_slice(&PLP_TERMINATOR_BYTES);
    assert_eq!(
        &payload[pos + PLP_UNKNOWN_LEN_BYTES.len()..],
        expected.as_slice()
    );
}

#[tokio::test]
async fn streamed_empty_xml_still_writes_bom() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

    client
        .begin_sp_executesql("SELECT @v".to_string(), vec![streamed_xml("@v")], ())
        .await
        .unwrap();
    client.end_streamed_param().await.unwrap();

    let payload = reassemble_sent(&sent.lock().unwrap());
    let pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&2u32.to_le_bytes());
    expected.extend_from_slice(&[0xFF, 0xFE]);
    expected.extend_from_slice(&PLP_TERMINATOR_BYTES);
    assert_eq!(
        &payload[pos + PLP_UNKNOWN_LEN_BYTES.len()..],
        expected.as_slice()
    );
}

#[tokio::test]
async fn streamed_xml_pending_byte_prevents_null() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

    client
        .begin_sp_executesql("SELECT @v".to_string(), vec![streamed_xml("@v")], ())
        .await
        .unwrap();
    client.write_streamed_chunk(b"<").await.unwrap();

    let error = client.write_streamed_null().unwrap_err();
    assert!(matches!(error, UsageError(_)));
    client.end_streamed_param().await.unwrap();

    let payload = reassemble_sent(&sent.lock().unwrap());
    let pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(&2u32.to_le_bytes());
    expected.extend_from_slice(&[0xFF, 0xFE]);
    expected.extend_from_slice(&1u32.to_le_bytes());
    expected.push(b'<');
    expected.extend_from_slice(&PLP_TERMINATOR_BYTES);
    assert_eq!(
        &payload[pos + PLP_UNKNOWN_LEN_BYTES.len()..],
        expected.as_slice()
    );
}

/// A streamed parameter marked NULL (before any chunk) is closed with
/// `PLP_NULL` — no unknown-length opener, no chunks, no terminator. Mirrors
/// msodbcsql's `VARMAX_LENGTH_NULL` for a data-at-execution NULL.
#[tokio::test]
async fn streamed_write_null_frames_plp_null() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

    client
        .begin_sp_executesql(
            "INSERT INTO t(v) VALUES (@v)".to_string(),
            vec![streamed_varbinary("@v")],
            (),
        )
        .await
        .unwrap();

    client.write_streamed_null().unwrap();
    let status = client.end_streamed_param().await.unwrap();
    assert!(matches!(
        status,
        StreamedParamStatus::Complete(
            StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
        )
    ));

    let payload = reassemble_sent(&sent.lock().unwrap());
    // The streamed @v value's length field is PLP_NULL and nothing follows it
    // (no chunks, no terminator), so it is the final value on the wire. Note
    // the positional @statement/@params args are themselves nvarchar(max) and
    // legitimately use PLP_UNKNOWN_LEN openers, so we assert on @v's PLP_NULL
    // being last rather than the absence of any opener in the whole payload.
    assert!(
        payload.ends_with(&PLP_NULL_BYTES),
        "a NULL streamed value must end the message with PLP_NULL and no terminator"
    );
    assert!(matches!(
        client.streamed_write_state,
        StreamedWriteState::Idle
    ));
}

/// Writing a chunk after marking the parameter NULL is a usage error, and the
/// stream stays usable (the message is not corrupted — nothing was written).
#[tokio::test]
async fn streamed_write_chunk_after_null_errors() {
    let (mut client, _sent) = create_capturing_client(vec![done_no_more()]);

    client
        .begin_sp_executesql(
            "INSERT INTO t(v) VALUES (@v)".to_string(),
            vec![streamed_varbinary("@v")],
            (),
        )
        .await
        .unwrap();

    client.write_streamed_null().unwrap();
    let err = client
        .write_streamed_chunk(&[0x01])
        .await
        .expect_err("cannot write data after NULL");
    assert!(matches!(err, UsageError(_)));
    // Still active: end can still close it as NULL.
    assert!(matches!(
        client.streamed_write_state,
        StreamedWriteState::Active(_)
    ));
    assert!(matches!(
        client.end_streamed_param().await.unwrap(),
        StreamedParamStatus::Complete(
            StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
        )
    ));
}
