// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[tokio::test]
async fn transaction_response_drains_each_done_variant_before_applying_envchange() {
    let intermediate = |status| DoneToken {
        status,
        cur_cmd: CurrentCommand::None,
        row_count: 0,
    };
    let more = || intermediate(DoneStatus::MORE);
    let final_done = || DoneToken {
        status: DoneStatus::COUNT,
        cur_cmd: CurrentCommand::BeginXact,
        row_count: 17,
    };
    // MS-TDS 2.2.7.7-2.2.7.8: DONEINPROC never ends a response, and
    // DONE_RPCINBATCH keeps a DONE or DONEPROC from ending it.
    for (intermediate, terminal) in [
        (Tokens::Done(more()), Tokens::Done(final_done())),
        (Tokens::DoneProc(more()), Tokens::DoneProc(final_done())),
        (Tokens::DoneInProc(more()), Tokens::DoneProc(final_done())),
        (
            Tokens::DoneInProc(intermediate(DoneStatus::empty())),
            Tokens::Done(final_done()),
        ),
        (
            Tokens::Done(intermediate(DoneStatus::RPC_IN_BATCH)),
            Tokens::Done(final_done()),
        ),
        (
            Tokens::DoneProc(intermediate(DoneStatus::RPC_IN_BATCH)),
            Tokens::DoneProc(final_done()),
        ),
    ] {
        let shape = format!("{intermediate:?}");
        let mut client = create_test_client_with_tokens(vec![
            intermediate,
            Tokens::EnvChange(crate::token::tokens::EnvChangeToken {
                sub_type: EnvChangeTokenSubType::BeginTransaction,
                change_type: (0u64, 47u64).into(),
            }),
            terminal,
        ]);

        assert!(!client.has_active_transaction(), "{shape}");
        client.consume_transaction_response().await.unwrap();
        assert_eq!(
            client.execution_context.get_transaction_descriptor(),
            47,
            "{shape}"
        );
        assert_eq!(
            client.count_map.get(&CurrentCommand::BeginXact),
            Some(&17),
            "{shape}"
        );
        assert!(!client.is_connection_dead(), "{shape}");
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
async fn transaction_response_drain_warning_omits_token_payload() {
    use tracing::instrument::WithSubscriber;
    // RETURNSTATUS 0x12345678 stands in for a decoded application value.
    let mut stream = error_token_bytes(3902, 16, "no matching BEGIN");
    stream.extend(done_bytes(DONE_MORE_ERROR));
    stream.extend([0x79, 0x78, 0x56, 0x34, 0x12]);
    let mut client = client_over_bytes(stream);

    let logs = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("off,mssql_tds=warn")
        .without_time()
        .with_ansi(false)
        .with_writer(logs.reopen().unwrap())
        .finish();
    let error = client
        .save_transaction("point".into())
        .with_subscriber(subscriber)
        .await
        .unwrap_err();

    assert_eq!(expect_sql_error(error).errors[0].number, 3902);
    let logs = std::fs::read_to_string(logs.path()).unwrap();
    let warning = logs
        .lines()
        .find(|line| line.contains("Transaction response drain failed after server errors"))
        .unwrap_or_else(|| panic!("{logs}"));
    assert!(
        warning.contains(
            "ProtocolError(\"Unexpected token while reading transaction request response: ReturnStatus\")"
        ),
        "{warning}"
    );
    assert!(!logs.contains("305419896"), "{logs}");
}

#[tokio::test]
async fn transaction_response_drain_error_aborts_stream_before_followup_send() {
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Save,
        DtcAddress,
    }

    let mut followups = Vec::new();
    for next_request in [Next::Save, Next::DtcAddress] {
        let tokens = [&[0x79, 7, 0, 0, 0][..], &done_bytes(DONE_FINAL)].concat();
        let (mut client, _peer) = transaction_client_over_live_peer(&tokens).await;
        let error = client.save_transaction("point".into()).await.unwrap_err();
        assert!(matches!(error, Error::ProtocolError(_)), "{error:?}");
        assert!(client.is_connection_dead());

        let next = match next_request {
            Next::Save => client.save_transaction("again".into()).await,
            Next::DtcAddress => client.get_dtc_address().await,
        };
        followups.push((next_request, matches!(next, Err(Error::ConnectionClosed(_)))));
    }
    assert!(
        followups.iter().all(|(_, closed)| *closed),
        "a follow-up request reused the trailing DONE after the drain failed: {followups:?}"
    );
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
    let server_error = DoneStatus::SERVER_ERROR.bits();
    let mut after_more = done_bytes(DoneStatus::MORE.bits());
    after_more.extend(done_bytes(server_error));
    for tokens in [
        done_bytes(DONE_ERROR_FINAL),
        done_bytes(server_error),
        after_more,
    ] {
        assert_transaction_response_retires(
            tokens,
            "Server reported error in DONE token without preceding ERROR token",
        )
        .await;
    }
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

async fn transaction_client_over_live_peer(
    first_response: &[u8],
) -> (TdsClient, tokio::io::DuplexStream) {
    use tokio::io::AsyncWriteExt;
    let (client_side, mut server_side) = tokio::io::duplex(8192);
    let packet = TestPacketBuilder::new(PacketType::TabularResult)
        .append_bytes(first_response)
        .build();
    server_side.write_all(&packet).await.unwrap();
    let transport = crate::test_packet_support::build_duplex_transport(client_side);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.recovery_context.session_recovery_negotiated = true;
    (client, server_side)
}

#[tokio::test]
async fn transaction_response_dropped_after_done_more_retires_connection() {
    #[derive(Debug, Clone, Copy)]
    enum Next {
        Commit,
        Save,
        DtcAddress,
        CursorBoundary,
    }
    for next_request in [Next::Commit, Next::Save, Next::DtcAddress, Next::CursorBoundary] {
        let (mut client, _peer) =
            transaction_client_over_live_peer(&done_bytes(DoneStatus::MORE.bits())).await;

        let pending = tokio::time::timeout(
            Duration::from_millis(200),
            client.save_transaction("point".into()),
        )
        .await;
        assert!(pending.is_err(), "the read after DONE_MORE must still be pending");

        assert!(client.is_connection_dead());
        assert!(client.probe_connection_dead(), "{next_request:?}");
        let next = tokio::time::timeout(Duration::from_secs(5), async {
            match next_request {
                Next::Commit => client.commit_transaction(None, None).await,
                Next::Save => client.save_transaction("again".into()).await,
                Next::DtcAddress => client.get_dtc_address().await,
                Next::CursorBoundary => client.check_and_reconnect(None, None).await.map(|_| ()),
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{next_request:?} read the abandoned response"));
        assert!(
            matches!(next, Err(Error::ConnectionClosed(_))),
            "{next_request:?}: {next:?}"
        );
        assert!(client.transport.connection_known_dead(), "{next_request:?}");
        assert!(!client.is_session_recovery_enabled(), "{next_request:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn transaction_response_keeps_server_errors_over_settled_cancellation() {
    use tokio::io::AsyncWriteExt;
    use tracing::instrument::WithSubscriber;
    let mut first = error_token_bytes(3902, 16, "no matching BEGIN");
    first.extend(done_bytes(DONE_MORE_ERROR));
    let (mut client, mut peer) = transaction_client_over_live_peer(&first).await;
    let cancel = CancelHandle::new();
    let token = cancel.cancel_token.clone();
    let attention_ack = TestPacketBuilder::new(PacketType::TabularResult)
        .append_bytes(&done_bytes(DoneStatus::ATTN.bits()))
        .build();
    let server = tokio::spawn(async move {
        // Paused time only advances once the client is blocked on the read
        // after DONE_MORE, so the ERROR has been collected by then.
        tokio::time::sleep(Duration::from_secs(1)).await;
        token.cancel();
        // The COMMIT request, then the ATTENTION as the next message.
        crate::test_packet_support::read_tds_message(&mut peer).await;
        assert_eq!(
            crate::test_packet_support::read_tds_message(&mut peer).await,
            crate::test_packet_support::ATTENTION_PACKET
        );
        peer.write_all(&attention_ack).await.unwrap();
        peer
    });

    let logs = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("off,mssql_tds=warn")
        .without_time()
        .with_ansi(false)
        .with_writer(logs.reopen().unwrap())
        .finish();
    let error = tokio::time::timeout(
        Duration::from_secs(30),
        client.commit_transaction_with_options(None, None, ExecuteOptions::new().cancel(&cancel)),
    )
    .with_subscriber(subscriber)
    .await
    .expect("a settled cancellation must not hang")
    .unwrap_err();
    // Joined so a framing mismatch in the peer fails the test; the peer stays
    // open for the liveness checks.
    let _peer = tokio::time::timeout(Duration::from_secs(30), server)
        .await
        .expect("the peer never finished")
        .unwrap_or_else(|error| panic!("the peer failed: {error:?}"));

    let diagnostics = expect_sql_error(error);
    assert_eq!(diagnostics.errors.len(), 1);
    assert_eq!(diagnostics.errors[0].number, 3902);
    assert!(!client.is_connection_dead());
    assert!(client.is_session_recovery_enabled());
    let logs = std::fs::read_to_string(logs.path()).unwrap();
    assert!(
        logs.lines().any(|line| line.contains(
            "Transaction response drain failed after server errors connection_retired=false"
        )),
        "{logs}"
    );
}

async fn assert_transaction_response_retires(tokens: Vec<u8>, expected: &str) {
    let mut client = client_over_bytes(tokens);
    client.recovery_context.session_recovery_negotiated = true;
    assert!(client.is_session_recovery_enabled());
    assert!(!client.is_connection_dead());

    let error = client.save_transaction("point".into()).await.unwrap_err();
    assert!(
        matches!(&error, Error::ProtocolError(message) if message == expected),
        "{error:?}"
    );
    assert!(client.is_connection_dead(), "{expected}");
    assert!(!client.is_session_recovery_enabled(), "{expected}");
    assert!(matches!(
        client.commit_transaction(None, None).await,
        Err(Error::ConnectionClosed(_))
    ));
}

#[derive(Debug, Clone, Copy)]
enum TransactionFollowUpRequest {
    Save,
    Commit,
    Rollback,
}

impl TransactionFollowUpRequest {
    const ALL: [Self; 3] = [Self::Save, Self::Commit, Self::Rollback];

    async fn send(self, client: &mut TdsClient) -> TdsResult<()> {
        match self {
            Self::Save => client.save_transaction("point".into()).await,
            Self::Commit => client.commit_transaction(None, None).await,
            Self::Rollback => {
                client
                    .rollback_transaction(Some("point".into()), None)
                    .await
            }
        }
    }
}

#[tokio::test]
async fn follow_up_requests_reject_known_dead_connection_before_sending() {
    for request in TransactionFollowUpRequest::ALL {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        request.send(&mut client).await.unwrap();
        assert_eq!(
            sent.lock().unwrap().first(),
            Some(&(PacketType::TransactionManager as u8)),
            "{request:?}"
        );

        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        client.mark_connection_dead();
        let result = request.send(&mut client).await;
        assert!(
            matches!(result, Err(Error::ConnectionClosed(_))),
            "{request:?}: {result:?}"
        );
        assert!(sent.lock().unwrap().is_empty(), "{request:?}");
    }
}

// A batch read to its end leaves its cancel handle and remaining timeout set;
// a transaction request must not read its response under them.
#[tokio::test]
async fn follow_up_requests_ignore_a_finished_batch_cancel_and_timeout() {
    for request in TransactionFollowUpRequest::ALL {
        let (mut client, _) = create_capturing_client(vec![done_no_more()]);
        let cancellation = CancelHandle::new();
        client.cancel_handle = Some(cancellation.child_handle());
        cancellation.cancel();
        let result = request.send(&mut client).await;
        assert!(result.is_ok(), "{request:?} with stale cancel: {result:?}");
        assert!(client.cancel_handle.is_none(), "{request:?}");

        // The in-memory transport never expires a zero budget, so assert the
        // budget the response read received, not only the cleared field.
        let (mut client, observed) = create_timeout_observing_client(vec![done_no_more()]);
        client.remaining_request_timeout = Some(Duration::ZERO);
        let result = request.send(&mut client).await;
        assert!(result.is_ok(), "{request:?} with stale timeout: {result:?}");
        assert_eq!(*observed.lock().unwrap(), vec![None], "{request:?}");
        assert!(client.remaining_request_timeout.is_none(), "{request:?}");
    }
}

#[tokio::test]
async fn follow_up_request_send_failure_retires_transport() {
    for request in TransactionFollowUpRequest::ALL {
        let (mut client, fail) = create_failing_capturing_client(vec![done_no_more()]);
        fail.store(true, std::sync::atomic::Ordering::SeqCst);

        let result = request.send(&mut client).await;
        assert!(
            matches!(&result, Err(Error::ConnectionClosed(message)) if message == "injected send failure"),
            "{request:?}: {result:?}"
        );
        assert!(client.is_connection_dead(), "{request:?}");
        // An interrupted packet write is retired without another write.
        assert!(client.transport.is_connection_dead(), "{request:?}");
    }
}
