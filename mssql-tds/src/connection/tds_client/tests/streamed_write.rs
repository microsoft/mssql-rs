// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.


    #[tokio::test]
    async fn final_streamed_param_retires_unsettled_cancellation() {
        let mut client = create_test_client_with_transport(TestTransport::with_tokens_then_error(
            Vec::new(),
            crate::error::Error::OperationCancelledError("unsettled cancellation".to_string()),
        ));
        client
            .begin_sp_executesql("SELECT @v".to_string(), vec![streamed_varbinary("@v")], ())
            .await
            .unwrap();
        let err = client.end_streamed_param().await.unwrap_err();
        assert!(matches!(
            err,
            crate::error::Error::OperationCancelledError(_)
        ));
        assert!(!client.has_open_batch());
        assert!(client.transport.connection_known_dead());
    }

    #[tokio::test]
    async fn begin_execute_prepared_skips_absent_orphans_without_unprepare() {
        for orphaned in [None, Some(sid(77))] {
            let (mut client, sent) = create_capturing_client(vec![]);
            let mut orphaned = orphaned;
            let mut statement = PreparedStatement::new("INSERT INTO t(v) VALUES (@v)");
            client
                .begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@v")],
                    &mut orphaned,
                    ExecuteOptions::new().timeout_secs(1),
                )
                .await
                .unwrap();
            assert!(orphaned.is_none());
            assert!(
                sent.lock().unwrap().is_empty(),
                "no cleanup RPC for an absent handle"
            );
            client.cancel_streamed_write().await;
        }
    }

    #[tokio::test]
    async fn begin_execute_prepared_release_failure_does_not_open_a_stream() {
        let (mut client, sent) = create_capturing_client(vec![]);
        let orphan_id = client.issue_statement_id();
        client.prepared_handles.insert(orphan_id, 77);
        let live_id = client.issue_statement_id();
        client.prepared_handles.insert(live_id, 99);
        let mut statement =
            PreparedStatement::materialized_for_test("INSERT INTO t(v) VALUES (@v)", live_id);
        let mut orphaned = Some(orphan_id);

        assert!(
            client
                .begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@v")],
                    &mut orphaned,
                    (),
                )
                .await
                .is_err()
        );
        assert!(orphaned.is_none(), "the release crossed its send boundary");
        assert_eq!(client.prepared_handles.get(&live_id), Some(&99));
        assert!(!client.prepared_handles.contains_key(&orphan_id));
        assert!(client.pending_capture.is_none());
        assert_eq!(statement.id(), Some(live_id));
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
        let bytes = sent.lock().unwrap();
        assert!(bytes.windows(4).any(|w| w == [0xFF, 0xFF, 0x0F, 0x00]));
        assert!(!bytes.windows(4).any(|w| w == [0xFF, 0xFF, 0x0D, 0x00]));
    }

    #[tokio::test]
    async fn begin_execute_prepared_invalid_parameter_keeps_orphan_without_io() {
        let (mut client, sent) = create_capturing_client(vec![]);
        let orphan_id = client.issue_statement_id();
        client.prepared_handles.insert(orphan_id, 77);
        let mut statement = PreparedStatement::new("INSERT INTO t(v) VALUES (@v)");
        let mut orphaned = Some(orphan_id);
        let mut param = streamed_varbinary("@v");
        param.name = None;
        assert!(matches!(
            client
                .begin_execute_prepared(&mut statement, vec![param], &mut orphaned, ())
                .await,
            Err(UsageError(_))
        ));
        assert_eq!(orphaned, Some(orphan_id));
        assert_eq!(client.prepared_handles.get(&orphan_id), Some(&77));
        assert!(sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn begin_execute_prepared_release_server_error_preserves_connection_reuse() {
        let (mut client, sent) = create_capturing_client(vec![
            Tokens::Error(crate::token::tokens::ErrorToken {
                number: 8179,
                state: 1,
                severity: 16,
                message: "Could not find prepared statement with handle 77.".to_string(),
                server_name: "test".to_string(),
                proc_name: String::new(),
                line_number: 1,
            }),
            done_no_more(),
            done_no_more(),
        ]);
        let orphan_id = client.issue_statement_id();
        client.prepared_handles.insert(orphan_id, 77);
        let mut orphaned = Some(orphan_id);
        let live_id = client.issue_statement_id();
        client.prepared_handles.insert(live_id, 99);
        let mut statement =
            PreparedStatement::materialized_for_test("INSERT INTO t(v) VALUES (@v)", live_id);

        let error = client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                (),
            )
            .await
            .unwrap_err();
        assert_eq!(expect_sql_error(error).errors[0].number, 8179);
        assert!(orphaned.is_none());
        assert_eq!(statement.id(), Some(live_id));
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
        assert!(!client.is_connection_dead());

        client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                (),
            )
            .await
            .unwrap();
        client.write_streamed_chunk(&[0xAA]).await.unwrap();
        assert!(matches!(
            client
                .end_execute_prepared_param(&mut statement, &mut orphaned)
                .await
                .unwrap(),
            StreamedParamStatus::Complete(_)
        ));
        assert_eq!(client.prepared_handles.len(), 1);
        assert_eq!(
            sent.lock()
                .unwrap()
                .windows(4)
                .filter(|w| *w == [0xFF, 0xFF, 0x0F, 0x00])
                .count(),
            1,
            "retry must not release the old handle twice"
        );
    }

    #[tokio::test]
    async fn begin_execute_prepared_cancelled_final_send_keeps_orphan_for_retry() {
        use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

        let tokens = (78..80)
            .flat_map(|handle| {
                [
                    Tokens::ReturnValue(ae_return_value_token(
                        "@handle",
                        ColumnValues::Int(handle),
                        None,
                    )),
                    done_no_more(),
                ]
            })
            .collect();
        let (mut client, sent) = create_capturing_client(tokens);
        let first_id = client.issue_statement_id();
        client.prepared_handles.insert(first_id, 77);
        let mut orphaned = Some(first_id);
        let mut statement = PreparedStatement::new("INSERT INTO t(v) VALUES (@v)");
        let cancellation = CancelHandle::new();
        let cancelled = cancellation.child_handle();
        cancellation.cancel();

        for handle in 77..79 {
            let id = orphaned.unwrap();
            let metadata = Arc::new(DescribeParameterEncryptionResult::new());
            client
                .prepared_param_encryption
                .insert(id, Arc::clone(&metadata));
            let offset = sent.lock().unwrap().len();
            for _ in 0..2 {
                client
                    .begin_execute_prepared(
                        &mut statement,
                        vec![streamed_varbinary("@v")],
                        &mut orphaned,
                        ExecuteOptions::new().cancel(&cancelled),
                    )
                    .await
                    .unwrap();
                let error = client
                    .end_execute_prepared_param(&mut statement, &mut orphaned)
                    .await
                    .unwrap_err();
                assert!(matches!(
                    error,
                    crate::error::Error::OperationCancelledError(_)
                ));
                assert_eq!(
                    sent.lock().unwrap().len(),
                    offset,
                    "nothing reached the server"
                );
                assert_eq!(orphaned, Some(id));
                assert!(statement.id().is_none());
                assert_eq!(client.prepared_handles.get(&id), Some(&handle));
                assert!(Arc::ptr_eq(
                    client.prepared_param_encryption.get(&id).unwrap(),
                    &metadata
                ));
                assert!(!client.is_connection_dead());
            }
            client
                .begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@v")],
                    &mut orphaned,
                    (),
                )
                .await
                .unwrap();
            assert_eq!(orphaned, Some(id));
            assert!(client.prepared_param_encryption.contains_key(&id));
            client.write_streamed_chunk(&[0xAA]).await.unwrap();
            assert!(matches!(
                client
                    .end_execute_prepared_param(&mut statement, &mut orphaned)
                    .await
                    .unwrap(),
                StreamedParamStatus::Complete(_)
            ));
            assert_eq!(client.prepared_handles.len(), 1);
            assert!(orphaned.is_none());
            assert!(!client.prepared_param_encryption.contains_key(&id));
            orphaned = statement.take_id();
            assert_eq!(
                client.prepared_handles.get(&orphaned.unwrap()),
                Some(&(handle + 1))
            );
        }
    }

    #[tokio::test]
    async fn begin_execute_prepared_cancels_during_release_without_opening_stream() {
        use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

        for send_started in [false, true] {
            let cancel = CancelHandle::new();
            let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
            if send_started {
                transport.cancel_after_send = Some(cancel.cancel_token.clone());
            } else {
                transport.cancel_on_writer_creation = Some(cancel.cancel_token.clone());
            }
            let sent = Arc::clone(&transport.sent);
            let mut client =
                create_test_client_with_any_transport(AnyTransport::dynamic(transport));
            let id = client.issue_statement_id();
            client.prepared_handles.insert(id, 77);
            client
                .prepared_param_encryption
                .insert(id, Arc::new(DescribeParameterEncryptionResult::new()));
            let mut orphaned = Some(id);
            let live_id = client.issue_statement_id();
            client.prepared_handles.insert(live_id, 99);
            let mut statement =
                PreparedStatement::materialized_for_test("INSERT INTO t(v) VALUES (@v)", live_id);

            assert!(!cancel.cancel_token.is_cancelled());
            let error = tokio::time::timeout(
                Duration::from_secs(1),
                client.begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@v")],
                    &mut orphaned,
                    ExecuteOptions::new().cancel(&cancel),
                ),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert!(cancel.cancel_token.is_cancelled());
            assert_eq!(orphaned, if send_started { None } else { Some(id) });
            assert_eq!(client.prepared_handles.contains_key(&id), !send_started);
            assert_eq!(
                client.prepared_param_encryption.contains_key(&id),
                !send_started
            );
            assert!(matches!(
                error,
                crate::error::Error::OperationCancelledError(_)
            ));
            // This scripted reader reports cancellation without acknowledging
            // ATTENTION. A release already sent cannot leave that link reusable.
            assert_eq!(client.is_connection_dead(), send_started);
            assert!(matches!(
                client.streamed_write_state,
                StreamedWriteState::Idle
            ));
            assert_eq!(client.prepared_handles.get(&live_id), Some(&99));
            let bytes = sent.lock().unwrap();
            assert_eq!(
                bytes
                    .windows(4)
                    .filter(|w| *w == [0xFF, 0xFF, 0x0F, 0x00])
                    .count(),
                usize::from(send_started)
            );
        }
    }

    #[tokio::test]
    async fn prepared_batch_unsent_release_keeps_orphan_for_retry_with_one_second_timeout() {
        for stream_results in [false, true] {
            let (mut client, sent) = create_capturing_client(vec![
                done_no_more(),
                Tokens::ReturnValue(ae_return_value_token(
                    "@handle",
                    ColumnValues::Int(78),
                    None,
                )),
                done_no_more(),
                batch_done_proc(false, false),
            ]);
            let id = client.issue_statement_id();
            client.prepared_handles.insert(id, 77);
            let mut orphaned = Some(id);
            let mut statement = PreparedStatement::new("SELECT 1");
            let cancellation = CancelHandle::new();
            let cancelled = cancellation.child_handle();
            cancellation.cancel();
            for _ in 0..2 {
                let error = client
                    .execute_prepared_batch_inner(
                        &mut statement,
                        vec![Ok((0, Vec::new()))],
                        &mut orphaned,
                        ExecuteOptions::new().cancel(&cancelled),
                        stream_results,
                    )
                    .await
                    .unwrap_err();
                assert!(matches!(
                    error,
                    crate::error::Error::OperationCancelledError(_)
                ));
                assert!(sent.lock().unwrap().is_empty());
                assert_eq!(orphaned, Some(id));
                assert_eq!(client.prepared_handles.get(&id), Some(&77));
                assert!(!client.is_connection_dead());
            }
            client
                .execute_prepared_batch_inner(
                    &mut statement,
                    vec![Ok((0, Vec::new()))],
                    &mut orphaned,
                    ExecuteOptions::new().timeout_secs(1),
                    stream_results,
                )
                .await
                .unwrap();
            assert!(orphaned.is_none());
            assert_eq!(client.prepared_handles.len(), 1);
            assert_eq!(
                client.prepared_handles.get(&statement.id().unwrap()),
                Some(&78)
            );
        }
    }

    /// Cancelling a parked `sp_prepexec` disarms the `@handle` capture. Leaving
    /// it armed would divert the next unrelated RPC's first RETURNVALUE into the
    /// handle map, aliasing a plan the statement never prepared.
    #[tokio::test]
    async fn cancel_streamed_write_disarms_the_prepexec_handle_capture() {
        let (mut client, _sent) = create_capturing_client(vec![]);
        let mut statement = PreparedStatement::new("INSERT INTO t(v) VALUES (@v)");
        let mut orphaned = None;

        client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                (),
            )
            .await
            .expect("begin must park for the streamed value");
        assert!(client.pending_capture.is_some());

        client.cancel_streamed_write().await;

        assert!(client.pending_capture.is_none());
        assert!(statement.id().is_none());
        assert!(client.prepared_handles.is_empty());
    }

    /// Opening a streamed RPC consumes the connection's pending RESETCONNECTION
    /// bit. Cancelling before the first packet goes out must return it, or the
    /// pool's one-shot reset is silently swallowed.
    #[tokio::test]
    async fn cancel_streamed_write_rearms_an_unsent_connection_reset() {
        use crate::message::messages::PacketStatusFlags;
        use crate::token::tokens::{EnvChangeContainer, EnvChangeToken, EnvChangeTokenSubType};

        // The request that ends up carrying the re-armed bit must see the
        // server acknowledge it, or the client declares the session dirty and
        // fails it - see `observe_response_token`.
        let (mut client, sent) = create_capturing_client(vec![
            Tokens::EnvChange(EnvChangeToken {
                sub_type: EnvChangeTokenSubType::ResetConnection,
                change_type: EnvChangeContainer::from((0u32, 0u32)),
            }),
            done_no_more(),
        ]);
        let mut statement = PreparedStatement::new("INSERT INTO t(v) VALUES (@v)");
        let mut orphaned = None;

        client.prepare_reset_connection(false);
        client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                (),
            )
            .await
            .expect("begin must park for the streamed value");
        assert!(
            sent.lock().unwrap().is_empty(),
            "the parked message must not have reached the network yet"
        );

        client.cancel_streamed_write().await;

        client
            .execute("SELECT 1".to_string(), ())
            .await
            .expect("the next request should succeed");

        let sent = sent.lock().unwrap();
        assert_eq!(
            sent[1] & PacketStatusFlags::ResetConnection as u8,
            PacketStatusFlags::ResetConnection as u8,
            "the reset the cancelled message consumed must ride the next request"
        );
    }

    /// Cancelling while idle must be a no-op that keeps the connection reusable.
    #[tokio::test]
    async fn cancel_streamed_write_on_idle_client_is_noop() {
        let mut client = create_test_client_with_tokens(vec![]);
        client.cancel_streamed_write().await;
        assert!(
            !client.is_connection_dead(),
            "cancelling while idle must not kill a reusable connection"
        );
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
    }

    /// Cancelling before any packet has left the client discards the request
    /// locally: nothing is written to the wire and the connection stays usable.
    #[tokio::test]
    async fn cancel_streamed_write_before_first_packet_discards_locally() {
        let (mut client, sent) = create_capturing_client(vec![]);
        let status = client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .expect("begin must park for streamed value");
        assert!(matches!(
            status,
            StreamedParamStatus::NeedData { param_name: _ }
        ));
        assert!(
            sent.lock().unwrap().is_empty(),
            "the RPC header must still be buffered, not on the wire"
        );

        client.cancel_streamed_write().await;

        assert!(
            sent.lock().unwrap().is_empty(),
            "a request the server never saw must not be cancelled over the wire"
        );
        assert!(
            !client.is_connection_dead(),
            "abandoning an unsent request must leave the connection reusable"
        );
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
        assert!(matches!(
            client.write_streamed_chunk(&[0x01]).await,
            Err(UsageError(_))
        ));
    }

    /// Cancelling after part of the request is on the wire closes the message
    /// with EOM | IGNORE so the server discards it, consumes the DONE it
    /// answers with, and keeps the connection reusable.
    #[tokio::test]
    async fn cancel_streamed_write_after_partial_send_ignores_and_drains() {
        use crate::message::messages::PacketStatusFlags;

        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .expect("begin must park for streamed value");

        // Overflow the payload buffer so at least one packet is flushed.
        client
            .write_streamed_chunk(&vec![0xABu8; 10_000])
            .await
            .unwrap();
        let sent_before_cancel = sent.lock().unwrap().len();
        assert!(
            sent_before_cancel > 0,
            "a large chunk must have flushed at least one packet"
        );

        client.cancel_streamed_write().await;

        // The trailing packet must carry EOM | IGNORE and no payload.
        let wire = sent.lock().unwrap().clone();
        let last = &wire[wire.len() - PacketWriter::PACKET_HEADER_SIZE..];
        assert_eq!(
            last[1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8,
            "the cancelled message must be terminated with an ignore packet"
        );
        assert_eq!(
            u16::from_be_bytes([last[2], last[3]]) as usize,
            PacketWriter::PACKET_HEADER_SIZE
        );

        assert!(
            !client.is_connection_dead(),
            "an ignored request leaves the connection clean for reuse"
        );
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
        assert!(matches!(
            client.write_streamed_chunk(&[0x01]).await,
            Err(UsageError(_))
        ));
    }

    /// If the ignore packet cannot be sent, the request is neither complete nor
    /// retracted, so the connection must be closed rather than handed back.
    #[tokio::test]
    async fn cancel_streamed_write_falls_back_to_close_when_ignore_fails() {
        let (mut client, fail) = create_failing_capturing_client(vec![done_no_more()]);
        client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .expect("begin must park for streamed value");
        client
            .write_streamed_chunk(&vec![0xABu8; 10_000])
            .await
            .unwrap();

        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        client.cancel_streamed_write().await;

        assert!(
            client.is_connection_dead(),
            "a request that could not be retracted must not be reused"
        );
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
    }

    /// The retraction is only complete once the DONE the server answers the
    /// ignore packet with has been consumed. If that read fails the next
    /// command on this connection would pick the DONE up as its own, so the
    /// connection is closed instead of pooled.
    #[tokio::test]
    async fn cancel_streamed_write_falls_back_to_close_when_the_drain_fails() {
        // No DONE queued: the ignore packet goes out but is never acknowledged.
        let (mut client, _sent) = create_capturing_client(vec![]);
        client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .expect("begin must park for streamed value");
        client
            .write_streamed_chunk(&vec![0xABu8; 10_000])
            .await
            .unwrap();

        client.cancel_streamed_write().await;

        assert!(
            client.is_connection_dead(),
            "an unacknowledged retraction leaves the stream desynchronized"
        );
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
    }

    /// Opens an RPC message with `payload_len` bytes and suspends it - the state
    /// a send site holds when serialization fails part-way.
    async fn suspend_message_with(client: &mut TdsClient, payload_len: usize) -> SuspendedMessage {
        suspend_message_under(client, payload_len, None).await
    }

    /// As [`suspend_message_with`], but the message carries `cancel_handle` the
    /// way a real request's writer does.
    async fn suspend_message_under(
        client: &mut TdsClient,
        payload_len: usize,
        cancel_handle: Option<&CancelHandle>,
    ) -> SuspendedMessage {
        let mut writer = PacketWriter::new(
            PacketType::RpcRequest,
            client.transport.as_writer(),
            None,
            cancel_handle,
        );
        writer
            .write_async(&vec![0xABu8; payload_len])
            .await
            .unwrap();
        writer.suspend()
    }

    /// Dropped locally, and `abandon` rather than `drop` because opening the
    /// message consumed the connection's pending RESETCONNECTION bit.
    #[tokio::test]
    async fn retract_partial_request_before_first_packet_discards_locally() {
        let (mut client, sent) = create_capturing_client(vec![]);
        client
            .transport
            .as_writer()
            .set_reset_mode(ResetConnectionMode::Reset);
        let message = suspend_message_with(&mut client, 16).await;
        assert!(message.nothing_sent());

        client.retract_partial_request(message).await;

        assert!(
            sent.lock().unwrap().is_empty(),
            "a request the server never saw must not be retracted over the wire"
        );
        assert_eq!(
            client.transport.as_writer().take_reset_mode(),
            ResetConnectionMode::Reset,
            "the abandoned message must hand its reset back to the connection"
        );
        assert!(
            !client.is_connection_dead(),
            "abandoning an unsent request must leave the connection reusable"
        );
    }

    /// Once a packet is on the wire the server is mid-message, so the request is
    /// closed with EOM | IGNORE and its DONE consumed.
    #[tokio::test]
    async fn retract_partial_request_after_partial_send_ignores_and_drains() {
        use crate::message::messages::PacketStatusFlags;

        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let message = suspend_message_with(&mut client, 10_000).await;
        assert!(
            !message.nothing_sent(),
            "a payload larger than one packet must have flushed"
        );

        client.retract_partial_request(message).await;

        let wire = sent.lock().unwrap().clone();
        let last = &wire[wire.len() - PacketWriter::PACKET_HEADER_SIZE..];
        assert_eq!(
            last[1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8,
            "the retracted message must be terminated with an ignore packet"
        );
        assert_eq!(
            u16::from_be_bytes([last[2], last[3]]) as usize,
            PacketWriter::PACKET_HEADER_SIZE,
            "the ignore packet carries no payload"
        );
        assert!(
            !client.is_connection_dead(),
            "a retracted request leaves the connection clean for reuse"
        );
    }

    /// Packet #1 recorded the RESETCONNECTION dispatch, but the server discards
    /// the whole ignored message, reset included. Unless the record is cleared
    /// and the bit re-armed, the withdrawal's own DONE reads as a request that
    /// ran without resetting and condemns a healthy connection.
    #[tokio::test]
    async fn retracting_hands_back_a_reset_the_server_discarded() {
        let (mut client, _sent) = create_capturing_client(vec![done_no_more()]);
        client.prepare_reset_connection(false);
        let message = suspend_message_with(&mut client, 10_000).await;
        assert!(!message.nothing_sent(), "the reset must be on the wire");

        client.retract_partial_request(message).await;

        assert!(
            !client.is_connection_dead(),
            "withdrawing a reset-carrying request must not condemn the connection"
        );
        assert_eq!(
            client.transport.as_writer().take_reset_mode(),
            ResetConnectionMode::Reset,
            "the discarded reset must ride the next request instead"
        );
    }

    /// The retraction must not inherit the caller's cancellation. The request is
    /// already over; a cancelled cleanup would strand the very message it exists
    /// to withdraw.
    #[tokio::test]
    async fn retracting_ignores_a_cancel_fired_against_the_request() {
        use crate::message::messages::PacketStatusFlags;

        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let parent = CancelHandle::new();
        let message = suspend_message_under(&mut client, 10_000, Some(&parent)).await;
        client.cancel_handle = Some(parent.child_handle());
        parent.cancel();

        client.retract_partial_request(message).await;

        let wire = sent.lock().unwrap().clone();
        let last = &wire[wire.len() - PacketWriter::PACKET_HEADER_SIZE..];
        assert_eq!(
            last[1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8,
            "a fired cancel must not stop the ignore packet"
        );
        assert!(
            !client.is_connection_dead(),
            "the drain must still run, leaving the connection reusable"
        );
    }

    /// A stalled withdrawal must time out and retire the transport: dropping a
    /// write mid-flight is safe only when nothing writes to that stream again.
    #[tokio::test(start_paused = true)]
    async fn the_ignore_packet_gives_up_on_a_stalled_peer() {
        let transport = TestTransport::new();
        let hang = Arc::clone(&transport.send_should_hang);
        let mut client = create_test_client_with_transport(transport);
        let message = suspend_message_with(&mut client, 10_000).await;

        hang.store(true, std::sync::atomic::Ordering::SeqCst);
        client.retract_partial_request(message).await;

        assert!(
            client.is_connection_dead(),
            "a withdrawal that cannot be written must retire the transport"
        );
    }

    /// A budget expiry on the *last* packet leaves the server holding the whole
    /// request, so there is nothing to withdraw. Sending `EOM | IGNORE` there
    /// would open a second message and leave its DONE for the next command;
    /// the request has to be cancelled with an attention instead.
    #[tokio::test]
    async fn a_complete_message_is_cancelled_rather_than_withdrawn() {
        let transport = TestTransport::new();
        let attentions = Arc::clone(&transport.attentions);
        let sent = Arc::clone(&transport.sent);
        let mut client = create_test_client_with_transport(transport);

        let mut writer = PacketWriter::new(
            PacketType::RpcRequest,
            client.transport.as_writer(),
            None,
            None,
        );
        writer.write_async(&[0xABu8; 16]).await.unwrap();
        writer.finalize().await.unwrap();
        let message = writer.suspend();
        assert!(message.message_complete(), "finalize sent the last packet");
        let sent_before = sent.lock().unwrap().len();

        client.retract_partial_request(message).await;

        assert_eq!(
            attentions.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a request the server has in full must be cancelled, not withdrawn"
        );
        assert_eq!(
            sent.lock().unwrap().len(),
            sent_before,
            "no second message may be opened to withdraw the first"
        );
        assert!(
            !client.transport.connection_known_dead(),
            "an acknowledged attention leaves the connection reusable"
        );
    }

    /// If the ignore packet cannot be sent, the request is neither complete nor
    /// retracted, so the socket is discarded rather than pooled.
    #[tokio::test]
    async fn retract_partial_request_falls_back_to_close_when_ignore_fails() {
        let (mut client, fail) = create_failing_capturing_client(vec![done_no_more()]);
        let message = suspend_message_with(&mut client, 10_000).await;

        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        client.retract_partial_request(message).await;

        assert!(
            client.is_connection_dead(),
            "a request that could not be retracted must not be reused"
        );
    }

    /// The retraction is only complete once the DONE is consumed. If that read
    /// fails, the next command would pick the DONE up as its own.
    #[tokio::test]
    async fn retract_partial_request_falls_back_to_close_when_the_drain_fails() {
        // No DONE queued: the ignore packet goes out but is never acknowledged.
        let (mut client, _sent) = create_capturing_client(vec![]);
        let message = suspend_message_with(&mut client, 10_000).await;

        client.retract_partial_request(message).await;

        assert!(
            client.is_connection_dead(),
            "an unacknowledged retraction leaves the stream desynchronized"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ignore_drain_timeout_preserves_session_recovery() {
        use crate::message::messages::PacketStatusFlags;

        let mut transport = TestTransport::new();
        transport.receive_should_hang = true;
        let closes = Arc::clone(&transport.close_calls);
        let sent = Arc::clone(&transport.sent);
        let mut client = create_test_client_with_transport(transport);
        client.recovery_context.session_recovery_negotiated = true;
        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(1);
        let message = suspend_message_under(&mut client, 10_000, Some(&cancel)).await;
        assert!(!message.send_incomplete());
        cancel.cancel();
        let started = tokio::time::Instant::now();

        tokio::time::timeout(
            Duration::from_secs(3),
            client.retract_partial_request(message),
        )
        .await
        .expect("the IGNORE drain must be bounded");

        assert_eq!(started.elapsed(), Duration::from_secs(1));
        assert!(client.is_connection_dead());
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
        {
            let wire = sent.lock().unwrap();
            let last = &wire[wire.len() - PacketWriter::PACKET_HEADER_SIZE..];
            assert_eq!(
                last[1],
                PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8
            );
        }
        client
            .recovery_context
            .client_context
            .as_mut()
            .unwrap()
            .connect_timeout = 0;
        let retry = client
            .execute("SELECT 1".to_string(), ())
            .await
            .unwrap_err();
        assert!(
            matches!(&retry, Error::SessionRecoveryFailed { .. }),
            "a clean-boundary drain timeout must remain recoverable: {retry:?}"
        );
        assert!(client.is_session_recovery_enabled());
    }

    /// The liveness check is the cached flag, never the socket-polling
    /// `is_connection_dead`: this runs with a half-written message outstanding,
    /// where a `try_read` probe could swallow the server's answer to it.
    #[tokio::test]
    async fn retract_partial_request_skips_the_withdrawal_on_a_dead_connection() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        client.prepare_reset_connection(false);
        let message = suspend_message_with(&mut client, 10_000).await;
        let sent_before = sent.lock().unwrap().len();
        client.transport.mark_known_dead();

        client.retract_partial_request(message).await;

        assert_eq!(
            sent.lock().unwrap().len(),
            sent_before,
            "no withdrawal may be attempted on a dead connection"
        );
        assert_eq!(
            client.transport.as_writer().take_reset_mode(),
            ResetConnectionMode::Reset,
            "the skipped message must still hand back the reset arm it took"
        );
    }

    /// Parameter validation covers the complete list before serialization, so
    /// a late encoded-length failure cannot flush the earlier large parameter.
    #[tokio::test]
    async fn a_send_site_rejects_encoded_overflow_before_writing() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let big = RpcParameter::new(
            Some("@big".to_string()),
            StatusFlags::NONE,
            SqlType::VarcharMax(Some(SqlString::from_utf8_string("a".repeat(20_000)))),
        );
        let overlong = RpcParameter::new(
            Some("@bad".to_string()),
            StatusFlags::NONE,
            SqlType::Varchar(
                Some(SqlString::from_utf8_string("abcdefghij".to_string())),
                1,
            ),
        );

        let result = client
            .execute_sp_executesql("SELECT @big, @bad".to_string(), vec![big, overlong], ())
            .await;

        assert_overlong_parameter_error(result.expect_err("the over-long value must be rejected"));
        assert!(
            sent.lock().unwrap().is_empty(),
            "preflight must reject every parameter before writing the RPC"
        );
        assert!(
            !client.is_connection_dead(),
            "a locally rejected request leaves the connection reusable"
        );
    }

    fn cursor_params_with_encoded_overflow() -> Vec<RpcParameter> {
        vec![
            RpcParameter::new(
                Some("@big".to_string()),
                StatusFlags::NONE,
                SqlType::VarcharMax(Some(SqlString::from_utf8_string("a".repeat(20_000)))),
            ),
            RpcParameter::new(
                Some("@bad".to_string()),
                StatusFlags::NONE,
                SqlType::Varchar(
                    Some(SqlString::from_utf8_string("abcdefghij".to_string())),
                    1,
                ),
            ),
        ]
    }

    fn assert_cursor_send_was_retracted(client: &TdsClient, sent: &Arc<std::sync::Mutex<Vec<u8>>>) {
        use crate::message::messages::PacketStatusFlags;

        let wire = sent.lock().unwrap().clone();
        assert!(
            wire.len() >= PacketWriter::PACKET_HEADER_SIZE,
            "expected at least one complete TDS packet, got {} bytes",
            wire.len()
        );
        let last = &wire[wire.len() - PacketWriter::PACKET_HEADER_SIZE..];
        assert_eq!(
            u16::from_be_bytes([last[2], last[3]]) as usize,
            PacketWriter::PACKET_HEADER_SIZE,
            "the withdrawal must end with a header-only TDS packet"
        );
        assert_eq!(
            last[1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8,
            "the half-sent cursor RPC must be withdrawn"
        );
        assert!(
            !client.is_connection_dead(),
            "a withdrawn cursor RPC must leave the connection reusable"
        );
    }

    fn assert_overlong_parameter_error(error: crate::error::Error) {
        assert!(matches!(
            error,
            crate::error::Error::EncodedValueTooLong {
                actual: 10,
                maximum: 1
            }
        ));
    }

    fn assert_cursor_parameter_preflight_sent_nothing(
        client: &TdsClient,
        sent: &Arc<std::sync::Mutex<Vec<u8>>>,
    ) {
        assert!(
            sent.lock().unwrap().is_empty(),
            "parameter preflight must complete before the cursor RPC is written"
        );
        assert!(
            !client.is_connection_dead(),
            "a locally rejected cursor RPC must leave the connection reusable"
        );
    }

    #[tokio::test]
    async fn cursor_open_with_params_rejects_encoded_overflow_before_writing() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

        let error = client
            .cursor_open_with_params(
                "SELECT @big, @bad",
                cursor_params_with_encoded_overflow(),
                crate::cursor::CursorScrollOption::FORWARD_ONLY,
                crate::cursor::CursorConcurrency::READONLY,
                0,
                None,
                None,
            )
            .await
            .expect_err("the over-long cursor parameter must fail");

        assert_overlong_parameter_error(error);
        assert_cursor_parameter_preflight_sent_nothing(&client, &sent);
    }

    #[tokio::test]
    async fn cursor_open_retracts_when_cancelled_after_a_flush() {
        let cancel = CancelHandle::new();
        let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
        let sent = Arc::clone(&transport.sent);
        transport.cancel_after_send = Some(cancel.cancel_token.clone());
        let mut client = create_test_client_with_transport(transport);

        let error = client
            .cursor_open(
                &"a".repeat(20_000),
                crate::cursor::CursorScrollOption::FORWARD_ONLY,
                crate::cursor::CursorConcurrency::READONLY,
                0,
                None,
                Some(&cancel),
            )
            .await
            .expect_err("cancellation after packet one must stop serialization");

        assert!(matches!(
            error,
            crate::error::Error::OperationCancelledError(_)
        ));
        assert_cursor_send_was_retracted(&client, &sent);
    }

    #[tokio::test]
    async fn cursor_prepare_retracts_when_cancelled_after_a_flush() {
        let cancel = CancelHandle::new();
        let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
        let sent = Arc::clone(&transport.sent);
        transport.cancel_after_send = Some(cancel.cancel_token.clone());
        let mut client = create_test_client_with_transport(transport);

        let error = client
            .cursor_prepare(
                &"a".repeat(20_000),
                "",
                crate::cursor::CursorScrollOption::FORWARD_ONLY,
                crate::cursor::CursorConcurrency::READONLY,
                None,
                Some(&cancel),
            )
            .await
            .expect_err("cancellation after packet one must stop serialization");

        assert!(matches!(
            error,
            crate::error::Error::OperationCancelledError(_)
        ));
        assert_cursor_send_was_retracted(&client, &sent);
    }

    #[tokio::test]
    async fn set_cursor_option_retracts_when_cancelled_after_a_flush() {
        let cancel = CancelHandle::new();
        let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
        let sent = Arc::clone(&transport.sent);
        transport.cancel_after_send = Some(cancel.cancel_token.clone());
        let mut client = create_test_client_with_transport(transport);

        let error = client
            .set_cursor_option(
                1,
                crate::cursor::CursorOptionCode::CursorName,
                crate::cursor::CursorOptionValue::String("a".repeat(20_000)),
                None,
                Some(&cancel),
            )
            .await
            .expect_err("cancellation after packet one must stop serialization");

        assert!(matches!(
            error,
            crate::error::Error::OperationCancelledError(_)
        ));
        assert_cursor_send_was_retracted(&client, &sent);
    }

    #[tokio::test]
    async fn perform_cursor_operation_rejects_encoded_overflow_before_writing() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

        let error = client
            .perform_cursor_operation(
                1,
                crate::cursor::CursorOperation::UPDATE,
                1,
                "",
                cursor_params_with_encoded_overflow(),
                None,
                None,
            )
            .await
            .expect_err("the over-long cursor parameter must fail");

        assert_overlong_parameter_error(error);
        assert_cursor_parameter_preflight_sent_nothing(&client, &sent);
    }

    #[tokio::test]
    async fn cursor_prepexec_rejects_encoded_overflow_before_writing() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

        let error = client
            .cursor_prepexec(
                "SELECT @big, @bad",
                cursor_params_with_encoded_overflow(),
                crate::cursor::CursorScrollOption::FORWARD_ONLY,
                crate::cursor::CursorConcurrency::READONLY,
                0,
                None,
                None,
            )
            .await
            .expect_err("the over-long cursor parameter must fail");

        assert_overlong_parameter_error(error);
        assert_cursor_parameter_preflight_sent_nothing(&client, &sent);
    }

    #[tokio::test]
    async fn cursor_execute_rejects_encoded_overflow_before_writing() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

        let error = client
            .cursor_execute(
                1,
                cursor_params_with_encoded_overflow(),
                crate::cursor::CursorScrollOption::FORWARD_ONLY,
                crate::cursor::CursorConcurrency::READONLY,
                0,
                None,
                None,
            )
            .await
            .expect_err("the over-long cursor parameter must fail");

        assert_overlong_parameter_error(error);
        assert_cursor_parameter_preflight_sent_nothing(&client, &sent);
    }

    /// The retraction runs on its own budget, so a request that had a timeout
    /// left does not have it spent by the withdrawal — and one that had none
    /// still gets a bounded drain rather than blocking forever.
    #[tokio::test]
    async fn retracting_does_not_spend_the_request_timeout() {
        for budget in [None, Some(Duration::from_secs(30))] {
            let (mut client, _sent) = create_capturing_client(vec![done_no_more()]);
            let message = suspend_message_with(&mut client, 10_000).await;
            client.remaining_request_timeout = budget;

            client.retract_partial_request(message).await;

            assert_eq!(
                client.remaining_request_timeout, budget,
                "the cancel budget must not leak into the request's"
            );
        }
    }

    /// The drain that consumes the withdrawal's DONE must run under
    /// [`CANCEL_TIMEOUT`], never under the request's own budget. A request
    /// without a timeout is the case that matters: inheriting its `None` would
    /// block forever on a server that never acknowledges the withdrawal, holding
    /// the connection with no way for the application to intervene.
    ///
    /// Asserting the budget the read was *given* is the whole property; that
    /// `tokio::time::timeout` honours a `Duration` is not this crate's to prove.
    #[tokio::test]
    async fn the_withdrawal_drain_runs_under_the_cancel_budget() {
        for request_budget in [None, Some(Duration::from_secs(3600))] {
            let (mut client, observed) = create_timeout_observing_client(vec![done_no_more()]);
            let message = suspend_message_with(&mut client, 10_000).await;
            client.remaining_request_timeout = request_budget;

            client.retract_partial_request(message).await;

            let seen = observed.lock().unwrap().clone();
            assert_eq!(seen.len(), 1, "the withdrawal reads exactly one DONE");
            assert_eq!(
                seen[0],
                Some(CANCEL_TIMEOUT),
                "request budget {request_budget:?} must not reach the withdrawal"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn configured_cancel_finishes_the_packet_then_withdraws_streamed_data() {
        for finish_parameter in [false, true] {
            let mut cancel = CancelHandle::new();
            cancel.set_cancel_timeout_secs(2);
            let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
            transport.send_delay = Some(Duration::from_millis(500));
            let sent = Arc::clone(&transport.sent);
            let attentions = Arc::clone(&transport.attentions);
            let mut client = create_test_client_with_transport(transport);
            client
                .begin_sp_executesql(
                    "SELECT @p".to_string(),
                    vec![streamed_varbinary("@p")],
                    ExecuteOptions::new().cancel(&cancel),
                )
                .await
                .unwrap();
            let task = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                cancel.cancel();
            });
            let start = tokio::time::Instant::now();
            let error = if finish_parameter {
                client.end_streamed_param().await.unwrap_err()
            } else {
                client
                    .write_streamed_chunk(&vec![7; 10_000])
                    .await
                    .unwrap_err()
            };
            task.await.unwrap();
            assert!(matches!(
                error,
                crate::error::Error::OperationCancelledError(_)
            ));
            assert_eq!(start.elapsed(), Duration::from_millis(500));
            assert!(!client.is_connection_dead());
            assert!(matches!(
                client.streamed_write_state,
                StreamedWriteState::Idle
            ));
            let bytes = sent.lock().unwrap();
            if finish_parameter {
                assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 1);
                assert_eq!(bytes[1] & 1, 1);
            } else {
                assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
                assert_eq!(&bytes[bytes.len() - 8..bytes.len() - 4], &[3, 3, 0, 8]);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn configured_cancel_retires_a_packet_that_cannot_finish() {
        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(1);
        let mut transport = TestTransport::new();
        transport.cancel_during_send = Some(cancel.cancel_token.clone());
        let sent = Arc::clone(&transport.sent);
        let closes = Arc::clone(&transport.close_calls);
        let mut client = create_test_client_with_transport(transport);
        client
            .begin_sp_executesql(
                "SELECT @p".to_string(),
                vec![streamed_varbinary("@p")],
                ExecuteOptions::new().cancel(&cancel),
            )
            .await
            .unwrap();
        let start = tokio::time::Instant::now();
        let error = client
            .write_streamed_chunk(&vec![7; 10_000])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::error::Error::OperationCancelledError(_)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        assert!(client.is_connection_dead());
        assert_eq!(
            sent.lock().unwrap().len(),
            8,
            "no IGNORE, ATTENTION or TLS shutdown after a partial packet"
        );
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn configured_withdrawal_shares_the_original_cancellation_deadline() {
        let (mut client, observed) = create_timeout_observing_client(vec![done_no_more()]);
        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(3);
        let message = suspend_message_under(&mut client, 10_000, Some(&cancel)).await;
        cancel.cancel();
        tokio::time::advance(Duration::from_secs(1)).await;
        client.retract_partial_request(message).await;
        assert_eq!(
            *observed.lock().unwrap(),
            vec![Some(Duration::from_secs(2))]
        );
        assert!(!client.is_connection_dead());
    }

    #[tokio::test(start_paused = true)]
    async fn configured_withdrawal_keeps_deadline_when_timeout_is_reset() {
        let (mut client, observed) = create_timeout_observing_client(vec![done_no_more()]);
        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(3);
        let message = suspend_message_under(&mut client, 10_000, Some(&cancel)).await;
        cancel.cancel();
        let deadline = message.cancellation_deadline().unwrap();
        cancel.set_cancel_timeout_secs(0);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(message.cancellation_deadline(), Some(deadline));
        assert!(matches!(
            message.check_cancellation(),
            Err(crate::error::Error::OperationCancelledError(_))
        ));
        client.retract_partial_request(message).await;
        assert_eq!(
            *observed.lock().unwrap(),
            vec![Some(Duration::from_secs(2))]
        );
        assert!(!client.is_connection_dead());
    }

    /// A parked streamed write owns the connection until it closes. A second
    /// execute would interleave its RPC into the half-written request.
    #[tokio::test]
    async fn begin_execute_prepared_rejects_a_second_call_while_streaming() {
        let (mut client, _sent) = create_capturing_client(vec![]);
        let mut statement = PreparedStatement::new("INSERT INTO t(v) VALUES (@v)");
        let mut orphaned = None;

        client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                (),
            )
            .await
            .expect("begin must park for the streamed value");

        let mut second = PreparedStatement::new("SELECT 1");
        let err = client
            .begin_execute_prepared(&mut second, Vec::new(), &mut orphaned, ())
            .await
            .expect_err("the connection is busy with a parked streamed write");
        assert!(matches!(err, UsageError(_)));
    }
