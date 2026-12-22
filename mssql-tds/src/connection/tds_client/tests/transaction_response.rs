// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[tokio::test]
async fn transaction_response_drains_each_done_variant_before_applying_envchange() {
    let more = || DoneToken {
        status: DoneStatus::MORE,
        cur_cmd: CurrentCommand::None,
        row_count: 0,
    };
    let final_done = || DoneToken {
        status: DoneStatus::COUNT,
        cur_cmd: CurrentCommand::BeginXact,
        row_count: 17,
    };
    for (intermediate, terminal) in [
        (Tokens::Done(more()), Tokens::Done(final_done())),
        (Tokens::DoneProc(more()), Tokens::DoneProc(final_done())),
        (Tokens::DoneInProc(more()), Tokens::DoneProc(final_done())),
    ] {
        let mut client = create_test_client_with_tokens(vec![
            intermediate,
            Tokens::EnvChange(crate::token::tokens::EnvChangeToken {
                sub_type: EnvChangeTokenSubType::BeginTransaction,
                change_type: (0u64, 47u64).into(),
            }),
            terminal,
        ]);

        assert!(!client.has_active_transaction());
        client.consume_transaction_response().await.unwrap();
        assert_eq!(client.execution_context.get_transaction_descriptor(), 47);
        assert_eq!(client.count_map.get(&CurrentCommand::BeginXact), Some(&17));
        assert!(!client.is_connection_dead());
    }
}

#[tokio::test]
async fn transaction_response_preserves_errors_across_done_more() {
    // MS-TDS 2.2.7.6 and 2.2.7.9: DONE_MORE at COMMIT, then the descriptor clears.
    let mut stream = vec![0xE3, 11, 0, 8, 8, 47, 0, 0, 0, 0, 0, 0, 0, 0];
    stream.extend(done_bytes(DONE_FINAL));
    stream.extend(error_token_bytes(50001, 16, "first diagnostic"));
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend([0xE3, 11, 0, 9, 0, 8, 47, 0, 0, 0, 0, 0, 0, 0]);
    stream.extend(error_token_bytes(50002, 16, "second diagnostic"));
    stream.extend(done_bytes(DONE_ERROR_FINAL));
    let mut client = client_over_bytes(stream);

    client
        .begin_transaction(TransactionIsolationLevel::ReadCommitted, None)
        .await
        .unwrap();
    assert!(client.has_active_transaction());
    let diagnostics = expect_sql_error(client.commit_transaction(None, None).await.unwrap_err());
    let errors: Vec<_> = diagnostics
        .errors
        .iter()
        .map(|error| (error.number, error.message.as_str()))
        .collect();
    assert_eq!(
        errors,
        [(50001, "first diagnostic"), (50002, "second diagnostic")]
    );
    assert!(!client.has_active_transaction());
    assert!(!client.is_connection_dead());
}

#[tokio::test]
async fn transaction_response_retires_on_unexpected_token() {
    // MS-TDS 2.2.7.18: RETURNSTATUS is a valid token, but not here.
    assert_transaction_response_retires(
        [&[0x79, 7, 0, 0, 0][..], &done_bytes(DONE_FINAL)].concat(),
        "Unexpected token while reading transaction request response: ReturnStatus",
    )
    .await;
}

#[tokio::test]
async fn transaction_response_retires_on_decode_failure() {
    assert_transaction_response_retires(
        vec![0xE3, 1, 0, 8],
        "Invalid BeginTransaction ENVCHANGE token length 1 (expected 11)",
    )
    .await;
}

#[tokio::test]
async fn transaction_response_retires_on_done_error_without_diagnostics() {
    assert_transaction_response_retires(
        done_bytes(DONE_ERROR_FINAL),
        "Server reported error in DONE token without preceding ERROR token",
    )
    .await;
}

#[tokio::test]
async fn transaction_response_retires_on_eof_after_done_more() {
    let mut client = client_over_bytes(done_bytes(DoneStatus::MORE.bits()));
    client.recovery_context.session_recovery_negotiated = true;

    let error = client.save_transaction("point".into()).await.unwrap_err();
    assert!(
        TdsClient::drain_failure_lost_the_transport(&error),
        "{error:?}"
    );
    assert!(client.is_connection_dead());
    assert!(client.is_session_recovery_enabled());
}

#[tokio::test]
async fn transaction_response_surfaces_server_errors_when_drain_fails() {
    let mut stream = error_token_bytes(3902, 16, "no matching BEGIN");
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend([0x79, 7, 0, 0, 0]);
    let mut client = client_over_bytes(stream);
    client.recovery_context.session_recovery_negotiated = true;

    let diagnostics = expect_sql_error(client.save_transaction("point".into()).await.unwrap_err());
    assert_eq!(diagnostics.errors.len(), 1);
    assert_eq!(diagnostics.errors[0].number, 3902);
    assert_eq!(diagnostics.errors[0].message, "no matching BEGIN");
    assert!(client.is_connection_dead());
    assert!(!client.is_session_recovery_enabled());
}

#[tokio::test]
async fn transaction_response_surfaces_error_chain_cut_by_eof() {
    let mut stream = error_token_bytes(3902, 16, "first");
    stream.extend(error_token_bytes(3903, 16, "second"));
    let mut client = client_over_bytes(stream);
    client.recovery_context.session_recovery_negotiated = true;

    let diagnostics = expect_sql_error(client.save_transaction("point".into()).await.unwrap_err());
    let numbers: Vec<_> = diagnostics.errors.iter().map(|e| e.number).collect();
    assert_eq!(numbers, [3902, 3903]);
    assert!(client.is_connection_dead());
    assert!(client.is_session_recovery_enabled());
}

async fn assert_transaction_response_retires(tokens: Vec<u8>, expected: &str) {
    let mut client = client_over_bytes(tokens);
    client.recovery_context.session_recovery_negotiated = true;
    assert!(client.is_session_recovery_enabled());
    assert!(!client.is_connection_dead());

    let error = client.save_transaction("point".into()).await.unwrap_err();
    assert!(
        matches!(&error, Error::ProtocolError(message) if message.starts_with(expected)),
        "{error:?}"
    );
    assert!(client.is_connection_dead(), "{expected}");
    assert!(!client.is_session_recovery_enabled(), "{expected}");
    assert!(matches!(
        client.commit_transaction(None, None).await,
        Err(Error::ConnectionClosed(_))
    ));
}
