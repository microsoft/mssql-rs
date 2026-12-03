// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.


    /// An *empty* chunk after marking the parameter NULL must still be a usage
    /// error, not a silent no-op: the empty-chunk short-circuit runs only after
    /// the NULL-sequencing check, so it cannot mask this caller mistake.
    #[tokio::test]
    async fn streamed_write_empty_chunk_after_null_errors() {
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
            .write_streamed_chunk(&[])
            .await
            .expect_err("an empty chunk after NULL must still error");
        assert!(matches!(err, UsageError(_)));
        assert!(matches!(
            client.end_streamed_param().await.unwrap(),
            StreamedParamStatus::Complete(
                StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
            )
        ));
    }

    /// Marking a parameter NULL after chunks were already written is a usage
    /// error: a value that has begun streaming cannot become NULL.
    #[tokio::test]
    async fn streamed_null_after_chunk_errors() {
        let (mut client, _sent) = create_capturing_client(vec![done_no_more()]);

        client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .unwrap();

        client.write_streamed_chunk(&[0x01, 0x02]).await.unwrap();
        let err = client
            .write_streamed_null()
            .expect_err("cannot mark NULL after chunks were written");
        assert!(matches!(err, UsageError(_)));
    }

    /// `write_streamed_null` with no active streamed parameter is a usage error.
    #[tokio::test]
    async fn streamed_null_without_active_stream_errors() {
        let (mut client, _sent) = create_capturing_client(vec![done_no_more()]);
        let err = client
            .write_streamed_null()
            .expect_err("no active streamed parameter");
        assert!(matches!(err, UsageError(_)));
    }

    /// A NULL streamed parameter followed by a normal streamed parameter: the
    /// first closes with `PLP_NULL`, the second frames its value normally, and the
    /// lifecycle advances NeedData -> NeedData -> Done.
    #[tokio::test]
    async fn streamed_write_null_then_value_param() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

        client
            .begin_sp_executesql(
                "INSERT INTO t(a, b) VALUES (@a, @b)".to_string(),
                vec![streamed_varbinary("@a"), streamed_varbinary("@b")],
                (),
            )
            .await
            .unwrap();

        // @a is NULL.
        client.write_streamed_null().unwrap();
        let status = client.end_streamed_param().await.unwrap();
        assert!(
            matches!(&status, StreamedParamStatus::NeedData { param_name } if param_name == "@b")
        );

        // @b carries a value.
        let value = [0x7Au8; 5];
        client.write_streamed_chunk(&value).await.unwrap();
        assert!(matches!(
            client.end_streamed_param().await.unwrap(),
            StreamedParamStatus::Complete(
                StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
            )
        ));

        let payload = reassemble_sent(&sent.lock().unwrap());
        // @b's value is framed after an unknown-length opener; @a contributed a
        // PLP_NULL and no opener.
        let b_pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
        let mut expected_b = Vec::new();
        expected_b.extend_from_slice(&(value.len() as u32).to_le_bytes());
        expected_b.extend_from_slice(&value);
        expected_b.extend_from_slice(&PLP_TERMINATOR_BYTES);
        assert_eq!(
            &payload[b_pos + PLP_UNKNOWN_LEN_BYTES.len()..],
            expected_b.as_slice()
        );
        assert!(
            find_last(&payload[..b_pos], &PLP_NULL_BYTES).is_some(),
            "@a must have emitted PLP_NULL before @b's value"
        );
    }

    /// Multiple chunks are each length-prefixed independently and the value is
    /// closed by exactly one terminator — the incremental multi-chunk case.
    #[tokio::test]
    async fn streamed_write_multiple_chunks_each_length_prefixed_single_terminator() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

        client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .unwrap();

        let chunks: [&[u8]; 3] = [&[0x01, 0x02], &[0x03, 0x04, 0x05], &[0x06]];
        for c in chunks {
            client.write_streamed_chunk(c).await.unwrap();
        }
        client.end_streamed_param().await.unwrap();

        let payload = reassemble_sent(&sent.lock().unwrap());
        let pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
        let after = &payload[pos + PLP_UNKNOWN_LEN_BYTES.len()..];

        let mut expected = Vec::new();
        for c in chunks {
            expected.extend_from_slice(&(c.len() as u32).to_le_bytes());
            expected.extend_from_slice(c);
        }
        expected.extend_from_slice(&PLP_TERMINATOR_BYTES);
        assert_eq!(after, expected.as_slice());
    }

    /// An empty chunk must be ignored, not written: a zero-length chunk header
    /// IS the terminator, so emitting one mid-value would truncate the value on
    /// the server. Protocol-safety analogue of the read-side early-terminator
    /// test.
    #[tokio::test]
    async fn streamed_write_empty_chunk_is_skipped_not_terminator() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

        client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .unwrap();

        client.write_streamed_chunk(&[0x11, 0x22]).await.unwrap();
        client.write_streamed_chunk(&[]).await.unwrap(); // must be a no-op
        client.end_streamed_param().await.unwrap();

        let payload = reassemble_sent(&sent.lock().unwrap());
        let pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
        let after = &payload[pos + PLP_UNKNOWN_LEN_BYTES.len()..];

        // Exactly one framed chunk followed by exactly one terminator; the empty
        // chunk contributed nothing.
        let mut expected = Vec::new();
        expected.extend_from_slice(&2u32.to_le_bytes());
        expected.extend_from_slice(&[0x11, 0x22]);
        expected.extend_from_slice(&PLP_TERMINATOR_BYTES);
        assert_eq!(after, expected.as_slice());
    }

    /// Two data-at-execution parameters advance NeedData(@a) -> NeedData(@b) ->
    /// Done, and both values are framed in order on the wire.
    #[tokio::test]
    async fn streamed_write_two_params_advances_need_data_then_done() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

        let status = client
            .begin_sp_executesql(
                "INSERT INTO t(a, b) VALUES (@a, @b)".to_string(),
                vec![streamed_varbinary("@a"), streamed_varbinary("@b")],
                (),
            )
            .await
            .unwrap();
        assert!(
            matches!(&status, StreamedParamStatus::NeedData { param_name } if param_name == "@a")
        );

        let a_value = [0xA1u8; 4];
        client.write_streamed_chunk(&a_value).await.unwrap();
        let status = client.end_streamed_param().await.unwrap();
        assert!(
            matches!(&status, StreamedParamStatus::NeedData { param_name } if param_name == "@b")
        );

        let b_value = [0xB2u8; 5];
        client.write_streamed_chunk(&b_value).await.unwrap();
        let status = client.end_streamed_param().await.unwrap();
        assert!(matches!(
            status,
            StreamedParamStatus::Complete(
                StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
            )
        ));

        // @b is the last streamed param: its opener is the last sentinel, and the
        // bytes after it are exactly @b's framed value + terminator.
        let payload = reassemble_sent(&sent.lock().unwrap());
        let b_pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
        let mut expected_b = Vec::new();
        expected_b.extend_from_slice(&(b_value.len() as u32).to_le_bytes());
        expected_b.extend_from_slice(&b_value);
        expected_b.extend_from_slice(&PLP_TERMINATOR_BYTES);
        assert_eq!(
            &payload[b_pos + PLP_UNKNOWN_LEN_BYTES.len()..],
            expected_b.as_slice()
        );

        // @a's opener precedes @b's, and its framed value + terminator sits right
        // after it (followed by @b's parameter header).
        let a_pos = find_last(&payload[..b_pos], &PLP_UNKNOWN_LEN_BYTES).unwrap();
        let mut expected_a = Vec::new();
        expected_a.extend_from_slice(&(a_value.len() as u32).to_le_bytes());
        expected_a.extend_from_slice(&a_value);
        expected_a.extend_from_slice(&PLP_TERMINATOR_BYTES);
        assert!(
            payload[a_pos + PLP_UNKNOWN_LEN_BYTES.len()..].starts_with(&expected_a),
            "@a's framed value + terminator must immediately follow its opener"
        );
        assert!(a_pos < b_pos, "@a must be serialized before @b");
    }

    /// With no data-at-execution parameter, `begin_sp_executesql` delegates to
    /// the atomic path: it sends the RPC, consumes the response, and returns
    /// Complete without parking any streamed state.
    #[tokio::test]
    async fn begin_without_data_at_exec_delegates_and_returns_complete() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

        let status = client
            .begin_sp_executesql(
                "INSERT INTO t(id) VALUES (@id)".to_string(),
                vec![RpcParameter::new(
                    Some("@id".to_string()),
                    StatusFlags::NONE,
                    SqlType::Int(Some(7)),
                )],
                (),
            )
            .await
            .unwrap();

        assert!(matches!(
            status,
            StreamedParamStatus::Complete(
                StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
            )
        ));
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
        assert!(
            !sent.lock().unwrap().is_empty(),
            "the atomic RPC should have been sent"
        );
    }

    /// Always Encrypted does not block the atomic fallback when there are no
    /// data-at-execution parameters.
    #[tokio::test]
    async fn begin_without_data_at_exec_allows_always_encrypted_atomic_fallback() {
        let mut client = client_over_bytes_with_ae(done_bytes(DONE_FINAL));

        let status = client
            .begin_sp_executesql("SELECT 1".to_string(), Vec::new(), ())
            .await
            .unwrap();

        assert!(matches!(
            status,
            StreamedParamStatus::Complete(
                StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
            )
        ));
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
    }

    /// A mid-value send failure aborts the streamed write: the error is
    /// surfaced, the parked message is dropped (state returns to `Idle`, not left
    /// `Active`/resumable), and the transport is closed so the incomplete RPC
    /// cannot desynchronize a later command.
    #[tokio::test]
    async fn streamed_write_chunk_send_failure_aborts_stream() {
        let (mut client, fail) = create_failing_capturing_client(vec![done_no_more()]);
        client.recovery_context.session_recovery_negotiated = true;

        client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .unwrap();
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Active(_)
        ));

        // Fail the next wire send; a chunk large enough to overflow the packet
        // payload buffer forces a flush (and thus a `send`) inside
        // write_streamed_chunk.
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let big = vec![0xABu8; 10_000];
        let _err = client
            .write_streamed_chunk(&big)
            .await
            .expect_err("a send failure must surface as an error");

        // The streamed write is aborted, not left resumable.
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
        assert!(
            client.is_connection_dead(),
            "an incomplete RPC must make the connection non-reusable"
        );

        // Further streamed calls now fail cleanly (no active stream) rather than
        // appending to the corrupt message.
        let followup = client
            .write_streamed_chunk(&[0x00])
            .await
            .expect_err("no active streamed parameter after abort");
        assert!(matches!(followup, UsageError(_)));
        let end = client
            .end_streamed_param()
            .await
            .expect_err("no active streamed parameter after abort");
        assert!(matches!(end, UsageError(_)));

        // A zero login budget proves recovery is reached without opening a socket.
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
            "a transport failure must remain recoverable: {retry:?}"
        );
        assert!(client.is_session_recovery_enabled());
    }

    /// A send failure while finalizing the last streamed parameter (flushing the
    /// terminator + message) aborts the same way: error surfaced, state `Idle`,
    /// transport closed.
    #[tokio::test]
    async fn end_streamed_param_send_failure_aborts_stream() {
        let (mut client, fail) = create_failing_capturing_client(vec![done_no_more()]);

        client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .unwrap();

        // A small chunk stays buffered (fits one packet, no send yet).
        client
            .write_streamed_chunk(&[0x01, 0x02, 0x03])
            .await
            .unwrap();

        // finalize() inside end_streamed_param flushes the message -> send fails.
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        let _err = client
            .end_streamed_param()
            .await
            .expect_err("finalize send failure must surface");

        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
        assert!(
            client.transport.connection_known_dead(),
            "a failed final send must make the connection non-reusable"
        );
    }

    /// Beginning a streamed execution while one is already active is rejected.
    #[tokio::test]
    async fn begin_while_stream_active_errors() {
        let (mut client, _sent) = create_capturing_client(vec![done_no_more()]);

        client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .unwrap();

        let err = client
            .begin_sp_executesql(
                "INSERT INTO t(v) VALUES (@v)".to_string(),
                vec![streamed_varbinary("@v")],
                (),
            )
            .await
            .expect_err("cannot begin a second streamed execution while one is active");
        assert!(matches!(err, UsageError(_)));
    }

    /// An unnamed data-at-execution parameter is rejected: streamed values must
    /// be named so `sp_executesql` can match them by name.
    #[tokio::test]
    async fn begin_rejects_unnamed_data_at_exec_param() {
        let mut client = create_test_client_with_tokens(vec![]);
        let bad =
            RpcParameter::data_at_exec(None, StatusFlags::NONE, StreamedSqlType::VarBinaryMax);

        let err = client
            .begin_sp_executesql("INSERT INTO t(v) VALUES (@v)".to_string(), vec![bad], ())
            .await
            .expect_err("unnamed data-at-exec parameter must be rejected");
        assert!(matches!(err, UsageError(_)));
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
    }

    #[tokio::test]
    async fn begin_rejects_encoded_byte_limit_on_data_at_exec_param() {
        let mut client = create_test_client_with_tokens(vec![]);
        let bad = RpcParameter::data_at_exec(
            Some("@v".to_string()),
            StatusFlags::NONE,
            StreamedSqlType::VarcharMax,
        )
        .with_narrow_string_byte_limit(1);

        let err = client
            .begin_sp_executesql("INSERT INTO t(v) VALUES (@v)".to_string(), vec![bad], ())
            .await
            .expect_err("streamed encoded-byte limits must be rejected before opening the RPC");
        assert!(matches!(err, UsageError(_)));
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
    }

    /// All non-streaming execute entry points must reject data-at-exec params
    /// with a usage error instead of panicking or writing malformed RPC values.
    #[tokio::test]
    async fn execute_sp_executesql_rejects_data_at_exec_params() {
        let mut client = create_test_client_with_tokens(vec![]);
        let err = client
            .execute_sp_executesql("SELECT @v".to_string(), vec![streamed_varbinary("@v")], ())
            .await
            .expect_err("streamed params are only valid via begin_sp_executesql");
        assert!(matches!(err, UsageError(_)));
    }

    #[tokio::test]
    async fn execute_stored_procedure_rejects_data_at_exec_params() {
        let mut client = create_test_client_with_tokens(vec![]);
        let err = client
            .execute_stored_procedure(
                "dbo.p".to_string(),
                None,
                Some(vec![streamed_varbinary("@v")]),
                (),
            )
            .await
            .expect_err("streamed params are only valid via begin_sp_executesql");
        assert!(matches!(err, UsageError(_)));
    }

    #[tokio::test]
    async fn execute_prepared_rejects_data_at_exec_params() {
        let mut client = create_test_client_with_tokens(vec![]);
        let mut statement = PreparedStatement::new("SELECT @v");
        let mut orphaned = None;
        let err = client
            .execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                (),
            )
            .await
            .expect_err("streamed params are only valid via begin_sp_executesql");
        assert!(matches!(err, UsageError(_)));
    }

    // ── begin_execute_prepared: data-at-execution keeps the prepared path ──
    //
    // Data-at-execution must not downgrade a prepared statement to ad-hoc
    // `sp_executesql`, so these pin the proc id that actually reaches the wire:
    // sp_prepexec (13) is `FF FF 0D 00`, sp_execute (12) is `FF FF 0C 00`.

    #[tokio::test]
    async fn begin_execute_prepared_streams_into_sp_prepexec_when_unmaterialized() {
        let (mut client, sent) = create_capturing_client(vec![
            Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
            done_no_more(),
        ]);
        let mut statement = PreparedStatement::new("INSERT INTO t(v) VALUES (@v)");
        let mut orphaned = None;

        let status = client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                (),
            )
            .await
            .expect("begin must park for the streamed value");
        assert!(matches!(status, StreamedParamStatus::NeedData { .. }));

        assert!(statement.id().is_none(), "a parked request has no identity");

        client.write_streamed_chunk(&[0xAA, 0xBB]).await.unwrap();
        let status = client
            .end_execute_prepared_param(&mut statement, &mut orphaned)
            .await
            .expect("closing the only streamed parameter completes the RPC");
        assert!(matches!(status, StreamedParamStatus::Complete(_)));
        let statement_id = statement
            .id()
            .expect("the completed send issues an identity");

        // Asserted after finalize: the parked prefix stays buffered until the
        // last parameter closes, so nothing is on the wire before that.
        assert!(
            sent.lock()
                .unwrap()
                .windows(4)
                .any(|w| w == [0xFF, 0xFF, 0x0D, 0x00]),
            "a data-at-execution prepare must go out as sp_prepexec"
        );
        assert_eq!(
            client.prepared_handles.get(&statement_id).copied(),
            Some(9),
            "the trailing @handle must materialize under the claimed identity"
        );
    }

    #[tokio::test]
    async fn begin_execute_prepared_streams_into_sp_execute_when_handle_is_live() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let statement_id = sid(1);
        let mut statement =
            PreparedStatement::materialized_for_test("INSERT INTO t(v) VALUES (@v)", statement_id);
        client.prepared_handles.insert(statement_id, 55);
        let mut orphaned = None;

        let status = client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                (),
            )
            .await
            .expect("begin must park for the streamed value");
        assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
        assert_eq!(
            statement.id(),
            Some(statement_id),
            "reuse must keep the statement's identity"
        );
        assert!(
            client.pending_capture.is_none(),
            "sp_execute returns no @handle, so no capture may be armed"
        );

        client.write_streamed_chunk(&[0xAA]).await.unwrap();
        let status = client
            .end_execute_prepared_param(&mut statement, &mut orphaned)
            .await
            .unwrap();
        assert!(matches!(status, StreamedParamStatus::Complete(_)));

        let bytes = sent.lock().unwrap().clone();
        assert!(
            bytes.windows(4).any(|w| w == [0xFF, 0xFF, 0x0C, 0x00]),
            "a live handle must be reused via sp_execute, not re-prepared"
        );
        // The @handle positional addressing plan 55 — see
        // `execute_prepared_reuses_a_live_handle_via_sp_execute` for the layout.
        let expected = [0x00, 0x00, 0x26, 0x04, 0x04, 0x37, 0x00, 0x00, 0x00];
        assert!(
            bytes.windows(expected.len()).any(|w| w == expected),
            "the streamed sp_execute must address the cached handle"
        );
    }

    /// With no streamed parameters the call is an ordinary prepared execute and
    /// reports its result directly rather than parking.
    #[tokio::test]
    async fn begin_execute_prepared_without_streamed_params_completes() {
        let (mut client, sent) = create_capturing_client(vec![
            Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
            done_no_more(),
        ]);
        let mut statement = PreparedStatement::new("SELECT 1");
        let mut orphaned = None;

        let status = client
            .begin_execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
            .await
            .expect("a materialized-only execute must not park");
        assert!(matches!(status, StreamedParamStatus::Complete(_)));
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
        assert!(
            sent.lock()
                .unwrap()
                .windows(4)
                .any(|w| w == [0xFF, 0xFF, 0x0D, 0x00])
        );
    }

    #[tokio::test]
    async fn begin_execute_prepared_piggybacks_each_orphan_with_one_second_timeout() {
        let tokens = (78..82)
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
        let mut statement =
            PreparedStatement::materialized_for_test("INSERT INTO t(v) VALUES (@v)", first_id);

        for handle in 77i32..81 {
            let mut orphaned = statement.take_id();
            let old_id = orphaned.unwrap();
            let offset = sent.lock().unwrap().len();
            let status = client
                .begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@v")],
                    &mut orphaned,
                    ExecuteOptions::new().timeout_secs(1),
                )
                .await
                .unwrap();
            assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
            assert_eq!(orphaned, Some(old_id));
            assert_eq!(client.prepared_handles.get(&old_id), Some(&handle));
            assert!(statement.id().is_none());
            match &client.streamed_write_state {
                StreamedWriteState::Idle => panic!("expected a parked stream"),
                StreamedWriteState::Active(state) => assert_eq!(state.timeout_sec, Some(1)),
            }

            assert_eq!(sent.lock().unwrap().len(), offset);

            client.cancel_streamed_write().await;
            assert_eq!(client.prepared_handles.get(&old_id), Some(&handle));
            assert_eq!(orphaned, Some(old_id));
            assert!(
                statement.take_id().is_none(),
                "cancel/rebind must not add an orphan"
            );
            assert!(client.pending_capture.is_none());
            assert_eq!(sent.lock().unwrap().len(), offset);

            client
                .begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@v")],
                    &mut orphaned,
                    ExecuteOptions::new().timeout_secs(1),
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
            assert!(orphaned.is_none());
            let wire = sent.lock().unwrap()[offset..].to_vec();
            assert_eq!(
                wire.windows(4)
                    .filter(|w| *w == [0xFF, 0xFF, 0x0D, 0x00])
                    .count(),
                1,
            );
            assert!(!wire.windows(4).any(|w| w == [0xFF, 0xFF, 0x0F, 0x00]));
            let mut parameter = vec![0, 1, 0x26, 4, 4];
            parameter.extend_from_slice(&handle.to_le_bytes());
            assert!(wire.windows(parameter.len()).any(|w| w == parameter));
            assert_eq!(client.prepared_handles.len(), 1);
            assert_eq!(
                client.prepared_handles.get(&statement.id().unwrap()),
                Some(&(handle + 1))
            );
        }
    }

    #[tokio::test]
    async fn prepared_stream_multiple_params_assigns_id_only_after_last() {
        let (mut client, _) = create_capturing_client(vec![
            Tokens::ReturnValue(ae_return_value_token(
                "@handle",
                ColumnValues::Int(78),
                None,
            )),
            done_no_more(),
        ]);
        let id = client.issue_statement_id();
        client.prepared_handles.insert(id, 77);
        let mut statement = PreparedStatement::new("SELECT @v, @w");
        let mut orphaned = Some(id);
        client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v"), streamed_varbinary("@w")],
                &mut orphaned,
                (),
            )
            .await
            .unwrap();
        client.write_streamed_null().unwrap();
        assert!(matches!(
            client
                .end_execute_prepared_param(&mut statement, &mut orphaned)
                .await
                .unwrap(),
            StreamedParamStatus::NeedData { .. }
        ));
        assert!(statement.id().is_none());
        assert_eq!(orphaned, Some(id));
        assert_eq!(client.prepared_handles.get(&id), Some(&77));
        client.write_streamed_chunk(&[]).await.unwrap();
        assert!(matches!(
            client
                .end_execute_prepared_param(&mut statement, &mut orphaned)
                .await
                .unwrap(),
            StreamedParamStatus::Complete(_)
        ));
        assert!(orphaned.is_none());
        assert_eq!(
            client.prepared_handles.get(&statement.id().unwrap()),
            Some(&78)
        );
        assert!(!client.prepared_handles.contains_key(&id));
    }

    #[tokio::test]
    async fn prepared_stream_partial_cancel_retains_orphan_and_metadata() {
        use crate::message::messages::PacketStatusFlags;
        use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let id = client.issue_statement_id();
        client.prepared_handles.insert(id, 77);
        let metadata = Arc::new(DescribeParameterEncryptionResult::new());
        client
            .prepared_param_encryption
            .insert(id, Arc::clone(&metadata));
        let mut statement = PreparedStatement::new("SELECT @v, @w");
        let mut orphaned = Some(id);
        client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v"), streamed_varbinary("@w")],
                &mut orphaned,
                (),
            )
            .await
            .unwrap();
        assert!(matches!(
            client.end_streamed_param().await,
            Err(UsageError(_))
        ));
        client.write_streamed_chunk(&[]).await.unwrap();
        client.write_streamed_null().unwrap();
        assert!(matches!(
            client.write_streamed_chunk(&[]).await,
            Err(UsageError(_))
        ));
        assert!(matches!(
            client
                .end_execute_prepared_param(&mut statement, &mut orphaned)
                .await
                .unwrap(),
            StreamedParamStatus::NeedData { .. }
        ));
        assert!(statement.id().is_none());
        assert_eq!(orphaned, Some(id));
        client
            .write_streamed_chunk(&vec![0xAB; 10_000])
            .await
            .unwrap();
        assert!(matches!(client.write_streamed_null(), Err(UsageError(_))));
        assert!(
            !sent.lock().unwrap().is_empty(),
            "the test must flush a partial packet"
        );
        client.cancel_streamed_write().await;
        let wire = sent.lock().unwrap();
        assert_eq!(
            wire[wire.len() - PacketWriter::PACKET_HEADER_SIZE + 1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8
        );
        assert!(statement.id().is_none());
        assert_eq!(orphaned, Some(id));
        assert_eq!(client.prepared_handles.get(&id), Some(&77));
        assert!(Arc::ptr_eq(
            client.prepared_param_encryption.get(&id).unwrap(),
            &metadata
        ));
        assert!(!client.is_connection_dead());
    }

    #[tokio::test]
    async fn prepared_stream_interrupted_send_retires_without_writing_again() {
        use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

        for (prior_packet, final_packet) in
            [(false, true), (true, true), (false, false), (true, false)]
        {
            let cancel = CancelHandle::new();
            let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
            transport.cancel_during_send = Some(cancel.cancel_token.clone());
            transport.sends_before_cancel = usize::from(prior_packet);
            let sent = Arc::clone(&transport.sent);
            let attentions = Arc::clone(&transport.attentions);
            let close_calls = Arc::clone(&transport.close_calls);
            let mut client = create_test_client_with_transport(transport);
            let id = client.issue_statement_id();
            client.prepared_handles.insert(id, 77);
            let metadata = Arc::new(DescribeParameterEncryptionResult::new());
            client
                .prepared_param_encryption
                .insert(id, Arc::clone(&metadata));
            let mut statement = PreparedStatement::new("SELECT @v");
            let mut orphaned = Some(id);
            client
                .begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@v")],
                    &mut orphaned,
                    ExecuteOptions::new().cancel(&cancel),
                )
                .await
                .unwrap();
            if prior_packet {
                client
                    .write_streamed_chunk(&vec![0xAB; 4096])
                    .await
                    .unwrap();
            }
            let offset = sent.lock().unwrap().len();
            assert_eq!(offset, if prior_packet { 4096 } else { 0 });
            let error = tokio::time::timeout(Duration::from_secs(1), async {
                if final_packet {
                    client
                        .end_execute_prepared_param(&mut statement, &mut orphaned)
                        .await
                        .map(|_| ())
                } else {
                    client.write_streamed_chunk(&vec![0xAB; 4096]).await
                }
            })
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
                offset + 8,
                "no IGNORE after a partial packet"
            );
            assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(
                close_calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "TLS shutdown must not write after interruption"
            );
            assert!(statement.id().is_none());
            assert_eq!(orphaned, Some(id));
            assert_eq!(client.prepared_handles.get(&id), Some(&77));
            assert!(Arc::ptr_eq(
                client.prepared_param_encryption.get(&id).unwrap(),
                &metadata
            ));
            assert!(client.pending_capture.is_none());
            for _ in 0..2 {
                client.cancel_streamed_write().await;
                assert!(matches!(
                    client.write_streamed_chunk(&[0xAB]).await,
                    Err(UsageError(_))
                ));
                assert_eq!(sent.lock().unwrap().len(), offset + 8);
                assert_eq!(close_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            }
        }
    }

    #[tokio::test]
    async fn prepared_stream_cancellation_between_packets_keeps_connection_reusable() {
        use crate::message::messages::PacketStatusFlags;

        let cancel = CancelHandle::new();
        let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
        transport.cancel_after_send = Some(cancel.cancel_token.clone());
        let sent = Arc::clone(&transport.sent);
        let close_calls = Arc::clone(&transport.close_calls);
        let mut client = create_test_client_with_transport(transport);
        let id = client.issue_statement_id();
        client.prepared_handles.insert(id, 77);
        let mut statement = PreparedStatement::new("SELECT @v");
        let mut orphaned = Some(id);
        client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                ExecuteOptions::new().cancel(&cancel),
            )
            .await
            .unwrap();
        client
            .write_streamed_chunk(&vec![0xAB; 4096])
            .await
            .unwrap();
        assert_eq!(
            sent.lock().unwrap().len(),
            4096,
            "exactly one packet completed"
        );
        assert!(cancel.cancel_token.is_cancelled());
        assert!(matches!(
            client
                .end_execute_prepared_param(&mut statement, &mut orphaned)
                .await,
            Err(crate::error::Error::OperationCancelledError(_))
        ));
        assert!(!client.is_connection_dead());
        assert_eq!(close_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(statement.id().is_none());
        assert_eq!(orphaned, Some(id));
        assert_eq!(client.prepared_handles.get(&id), Some(&77));
        let wire = sent.lock().unwrap();
        assert_eq!(wire.len(), 4096 + PacketWriter::PACKET_HEADER_SIZE);
        assert_eq!(
            wire[4097],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8
        );
    }

    #[tokio::test]
    async fn prepared_stream_failed_final_send_retains_ownership() {
        let (mut client, fail) = create_failing_capturing_client(vec![]);
        let id = client.issue_statement_id();
        client.prepared_handles.insert(id, 77);
        let mut statement = PreparedStatement::new("SELECT @v");
        let mut orphaned = Some(id);
        client
            .begin_execute_prepared(
                &mut statement,
                vec![streamed_varbinary("@v")],
                &mut orphaned,
                (),
            )
            .await
            .unwrap();
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            client
                .end_execute_prepared_param(&mut statement, &mut orphaned)
                .await
                .is_err()
        );
        assert!(statement.id().is_none());
        assert_eq!(orphaned, Some(id));
        assert_eq!(client.prepared_handles.get(&id), Some(&77));
        assert!(client.pending_capture.is_none());
    }

    #[tokio::test]
    async fn prepared_stream_completed_send_consumes_orphan_on_error() {
        use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;

        // The first case fails while reading the response; the second fails
        // the writer's timeout check after the final packet reached the peer.
        for delayed_send in [false, true] {
            let mut transport = TestTransport::new();
            if delayed_send {
                transport.send_completion_delay = Some(Duration::from_millis(2100));
            }
            let sent = Arc::clone(&transport.sent);
            let attentions = Arc::clone(&transport.attentions);
            let mut client = create_test_client_with_transport(transport);
            let id = client.issue_statement_id();
            client.prepared_handles.insert(id, 77);
            client
                .prepared_param_encryption
                .insert(id, Arc::new(DescribeParameterEncryptionResult::new()));
            let mut statement = PreparedStatement::new("SELECT @v");
            let mut orphaned = Some(id);
            client
                .begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@v")],
                    &mut orphaned,
                    ExecuteOptions::new().timeout_secs(1),
                )
                .await
                .unwrap();
            let error = client
                .end_execute_prepared_param(&mut statement, &mut orphaned)
                .await
                .unwrap_err();
            if delayed_send {
                assert!(matches!(error, crate::error::Error::TimeoutError(_)));
                assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 1);
            }
            assert!(statement.id().is_some());
            assert!(orphaned.is_none());
            assert!(!client.prepared_handles.contains_key(&id));
            assert!(!client.prepared_param_encryption.contains_key(&id));
            let wire = sent.lock().unwrap();
            assert_eq!(wire[1] & 1, 1, "the final EOM packet must have been sent");
        }
    }

    #[tokio::test]
    async fn prepared_stream_cross_identity_orphan_uses_standalone_release() {
        let (mut client, sent) = create_capturing_client(vec![
            done_no_more(),
            done_no_more(),
            done_no_more(),
            done_no_more(),
        ]);
        let live_id = client.issue_statement_id();
        client.prepared_handles.insert(live_id, 99);
        let mut statement = PreparedStatement::materialized_for_test("SELECT @v", live_id);
        for _ in 0..2 {
            let old_id = client.issue_statement_id();
            client.prepared_handles.insert(old_id, 77);
            let mut orphaned = Some(old_id);
            let offset = sent.lock().unwrap().len();
            let cancel = CancelHandle::new();
            client
                .begin_execute_prepared(
                    &mut statement,
                    vec![streamed_varbinary("@v")],
                    &mut orphaned,
                    ExecuteOptions::new().timeout_secs(1).cancel(&cancel),
                )
                .await
                .unwrap();
            assert!(orphaned.is_none());
            assert!(!client.prepared_handles.contains_key(&old_id));
            assert_eq!(statement.id(), Some(live_id));
            assert!(
                client.cancel_handle.is_some(),
                "unprepare must restore the execution token"
            );
            assert!(matches!(
                client
                    .end_execute_prepared_param(&mut statement, &mut orphaned)
                    .await
                    .unwrap(),
                StreamedParamStatus::Complete(_)
            ));
            let wire = sent.lock().unwrap()[offset..].to_vec();
            assert_eq!(
                wire.windows(4)
                    .filter(|w| *w == [0xFF, 0xFF, 0x0F, 0x00])
                    .count(),
                1
            );
            assert_eq!(
                wire.windows(4)
                    .filter(|w| *w == [0xFF, 0xFF, 0x0C, 0x00])
                    .count(),
                1
            );
            assert!(!wire.windows(4).any(|w| w == [0xFF, 0xFF, 0x0D, 0x00]));
            assert_eq!(client.prepared_handles.get(&live_id), Some(&99));
        }
    }

    #[tokio::test]
    async fn internal_unprepare_retains_an_unsent_orphan_on_cancellation() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let id = client.issue_statement_id();
        client.prepared_handles.insert(id, 77);
        let mut orphaned = Some(id);
        let cancel = CancelHandle::new();
        cancel.cancel();
        let error = client
            .unprepare_orphan(
                &mut orphaned,
                ExecuteOptions::new().timeout_secs(1).cancel(&cancel),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::error::Error::OperationCancelledError(_)
        ));
        assert_eq!(orphaned, Some(id));
        assert!(client.prepared_handles.contains_key(&id));
        assert!(sent.lock().unwrap().is_empty());
        client
            .unprepare_orphan(&mut orphaned, ExecuteOptions::new())
            .await
            .unwrap();
        assert!(orphaned.is_none());
        assert!(!client.prepared_handles.contains_key(&id));
        assert!(client.cancel_handle.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn internal_unprepare_cancellation_bounds_a_stalled_write() {
        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(1);
        let mut transport = TestTransport::new();
        transport.cancel_during_send = Some(cancel.cancel_token.clone());
        let sent = Arc::clone(&transport.sent);
        let closes = Arc::clone(&transport.close_calls);
        let mut client = create_test_client_with_transport(transport);
        let id = client.issue_statement_id();
        client.prepared_handles.insert(id, 77);
        let mut orphaned = Some(id);
        let start = tokio::time::Instant::now();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            client.unprepare_orphan(&mut orphaned, ExecuteOptions::new().cancel(&cancel)),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(
            error,
            crate::error::Error::OperationCancelledError(_)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        assert!(client.is_connection_dead());
        assert!(
            orphaned.is_none(),
            "an attempted release is not safe to resend"
        );
        assert!(!client.prepared_handles.contains_key(&id));
        assert_eq!(sent.lock().unwrap().len(), 8);
        assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn request_write_timeout_retires_a_stalled_send_without_external_cancellation() {
        for configured_cancel in [false, true] {
            for operation in ["batch", "rpc", "begin", "commit", "rollback"] {
                let mut cancel = CancelHandle::new();
                cancel.set_cancel_timeout_secs(1);
                let mut transport = TestTransport::new();
                transport.close_should_hang = true;
                transport
                    .send_should_hang
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                transport.send_prefix_before_hang = true;
                let sent = Arc::clone(&transport.sent);
                let closes = Arc::clone(&transport.close_calls);
                let attentions = Arc::clone(&transport.attentions);
                let mut client = create_test_client_with_transport(transport);
                client.recovery_context.session_recovery_negotiated = true;
                let start = tokio::time::Instant::now();
                let result = tokio::time::timeout(Duration::from_secs(5), async {
                    let mut options = ExecuteOptions::new().timeout_secs(1);
                    if configured_cancel {
                        options = options.cancel(&cancel);
                    }
                    match operation {
                        "batch" => client
                            .execute("SELECT 1".to_string(), options)
                            .await
                            .map(|_| ()),
                        "rpc" => client
                            .execute_sp_executesql("SELECT 1".to_string(), Vec::new(), options)
                            .await
                            .map(|_| ()),
                        "begin" => {
                            client
                                .begin_transaction_with_options(
                                    TransactionIsolationLevel::NoChange,
                                    None,
                                    options,
                                )
                                .await
                        }
                        "commit" => {
                            client
                                .commit_transaction_with_options(None, None, options)
                                .await
                        }
                        "rollback" => {
                            client
                                .rollback_transaction_with_options(None, None, options)
                                .await
                        }
                        _ => unreachable!(),
                    }
                })
                .await
                .expect("the request's write deadline must fire before the watchdog");
                assert!(matches!(result, Err(crate::error::Error::TimeoutError(_))));
                assert_eq!(start.elapsed(), Duration::from_secs(1), "{operation}");
                assert!(!cancel.cancel_token.is_cancelled());
                assert!(client.is_connection_dead(), "{operation}");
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
                    "{operation}: an interrupted write must not enter recovery: {retry:?}"
                );
                assert!(!client.is_session_recovery_enabled(), "{operation}");
                assert_eq!(sent.lock().unwrap().len(), 8, "{operation}");
                assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
                assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_deadline_also_bounds_cancellation_while_sending() {
        for (request_timeout, cancellation_timeout, expected_millis) in [
            (Some(1), 120, 1000),
            (Some(5), 1, 1250),
            (Some(0), 1, 1250),
            (None, 1, 1250),
        ] {
            let mut cancel = CancelHandle::new();
            cancel.set_cancel_timeout_secs(cancellation_timeout);
            let mut transport = TestTransport::new();
            transport.send_delay = Some(Duration::from_millis(250));
            transport.cancel_during_send = Some(cancel.cancel_token.clone());
            let sent = Arc::clone(&transport.sent);
            let closes = Arc::clone(&transport.close_calls);
            let attentions = Arc::clone(&transport.attentions);
            let mut client = create_test_client_with_transport(transport);
            let started = tokio::time::Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                client.execute(
                    "SELECT 1".to_string(),
                    ExecuteOptions {
                        timeout: request_timeout,
                        cancel: Some(&cancel),
                        ..ExecuteOptions::default()
                    },
                ),
            )
            .await
            .expect("overlapping cancellation must not extend the request write deadline");

            assert!(matches!(
                result,
                Err(crate::error::Error::OperationCancelledError(_))
            ));
            assert_eq!(started.elapsed(), Duration::from_millis(expected_millis));
            assert!(client.is_connection_dead());
            assert_eq!(sent.lock().unwrap().len(), 8);
            assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn statement_write_timeout_retires_a_slow_send_without_a_grace_period() {
        for operation in ["batch", "rpc"] {
            let mut transport = TestTransport::new();
            transport.send_delay = Some(Duration::from_secs(2));
            let sent = Arc::clone(&transport.sent);
            let closes = Arc::clone(&transport.close_calls);
            let attentions = Arc::clone(&transport.attentions);
            let mut client = create_test_client_with_transport(transport);
            let options = ExecuteOptions::new().timeout_secs(1);
            let started = tokio::time::Instant::now();
            let result = match operation {
                "batch" => client
                    .execute("SELECT 1".to_string(), options)
                    .await
                    .map(|_| ()),
                "rpc" => client
                    .execute_sp_executesql("SELECT 1".to_string(), Vec::new(), options)
                    .await
                    .map(|_| ()),
                _ => unreachable!(),
            };
            assert!(
                matches!(result, Err(crate::error::Error::TimeoutError(_))),
                "{operation}"
            );
            assert_eq!(started.elapsed(), Duration::from_secs(1), "{operation}");
            assert!(client.is_connection_dead(), "{operation}");
            assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(client.execute("SELECT 1".to_string(), ()).await.is_err());
            assert!(sent.lock().unwrap().is_empty(), "{operation}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_close_after_interrupted_write_never_shuts_down_the_stream() {
        let mut transport = TestTransport::new();
        transport
            .send_should_hang
            .store(true, std::sync::atomic::Ordering::SeqCst);
        transport.send_prefix_before_hang = true;
        transport.close_should_hang = true;
        let sent = Arc::clone(&transport.sent);
        let attentions = Arc::clone(&transport.attentions);
        let mut client = create_test_client_with_transport(transport);
        let started = tokio::time::Instant::now();
        let error = client
            .execute(
                "SELECT 1".to_string(),
                ExecuteOptions::new().timeout_secs(1),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, Error::TimeoutError(_)));

        tokio::time::timeout(Duration::from_secs(1), client.close_connection())
            .await
            .expect("closing an interrupted stream must not attempt a TLS shutdown")
            .unwrap();

        assert_eq!(started.elapsed(), Duration::from_secs(1));
        assert_eq!(sent.lock().unwrap().len(), 8);
        assert_eq!(attentions.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_request_write_does_not_inherit_the_cancellation_budget() {
        for operation in ["batch", "commit"] {
            for timeout in [None, Some(0)] {
                let mut cancel = CancelHandle::new();
                cancel.set_cancel_timeout_secs(1);
                let mut transport = TestTransport::with_tokens(vec![done_no_more()]);
                transport.send_delay = Some(Duration::from_secs(2));
                let mut client = create_test_client_with_transport(transport);
                let started = tokio::time::Instant::now();
                let options = ExecuteOptions {
                    timeout,
                    cancel: Some(&cancel),
                    ..ExecuteOptions::default()
                };
                let result = match operation {
                    "batch" => client
                        .execute("SELECT 1".to_string(), options)
                        .await
                        .map(|_| ()),
                    "commit" => {
                        client
                            .commit_transaction_with_options(None, None, options)
                            .await
                    }
                    _ => unreachable!(),
                };
                result.unwrap();
                assert_eq!(started.elapsed(), Duration::from_secs(2), "{operation}");
                assert!(!cancel.cancel_token.is_cancelled());
                assert!(!client.is_connection_dead());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn transaction_requests_cancellation_bounds_and_retires_stalled_writes() {
        for operation in ["begin", "commit", "rollback"] {
            let mut cancel = CancelHandle::new();
            cancel.set_cancel_timeout_secs(1);
            let mut transport = TestTransport::new();
            transport.cancel_during_send = Some(cancel.cancel_token.clone());
            let sent = Arc::clone(&transport.sent);
            let closes = Arc::clone(&transport.close_calls);
            let mut client = create_test_client_with_transport(transport);
            let start = tokio::time::Instant::now();
            let error = tokio::time::timeout(Duration::from_secs(5), async {
                let options = ExecuteOptions::new().cancel(&cancel);
                match operation {
                    "begin" => {
                        client
                            .begin_transaction_with_options(
                                TransactionIsolationLevel::NoChange,
                                None,
                                options,
                            )
                            .await
                    }
                    "commit" => {
                        client
                            .commit_transaction_with_options(None, None, options)
                            .await
                    }
                    "rollback" => {
                        client
                            .rollback_transaction_with_options(None, None, options)
                            .await
                    }
                    _ => unreachable!(),
                }
            })
            .await
            .unwrap()
            .unwrap_err();
            assert!(matches!(
                error,
                crate::error::Error::OperationCancelledError(_)
            ));
            assert_eq!(start.elapsed(), Duration::from_secs(1), "{operation}");
            assert!(client.is_connection_dead(), "{operation}");
            assert!(!client.has_active_transaction());
            assert_eq!(sent.lock().unwrap().len(), 8, "{operation}");
            assert_eq!(
                closes.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{operation}"
            );
        }
    }

    #[tokio::test]
    async fn bulk_transaction_requests_use_subsecond_response_deadline() {
        let transport = TestTransport::with_tokens(vec![done_no_more(), done_no_more()]);
        let timeouts = Arc::clone(&transport.receive_timeouts);
        let mut client = create_test_client_with_transport(transport);
        let deadline = Instant::now() + Duration::from_millis(200);
        for request in [
            TransactionManagementType::Begin(CreateTxnParams {
                level: TransactionIsolationLevel::ReadCommitted,
                name: None,
            }),
            TransactionManagementType::Commit {
                name: None,
                create_txn_params: None,
            },
        ] {
            client
                .execute_transaction_request(request, ().into(), Some(deadline))
                .await
                .unwrap();
        }
        let timeouts = timeouts.lock().unwrap();
        assert_eq!(timeouts.len(), 2);
        assert!(
            timeouts.iter().all(|timeout| timeout
                .is_some_and(|remaining| remaining > Duration::ZERO
                    && remaining <= Duration::from_millis(200)))
        );
    }

    #[tokio::test]
    async fn transaction_options_bound_reads_without_leaking_into_later_requests() {
        let transport =
            TestTransport::with_tokens(vec![done_no_more(), done_no_more(), done_no_more()]);
        let timeouts = Arc::clone(&transport.receive_timeouts);
        let mut client = create_test_client_with_transport(transport);
        let mut cancel = CancelHandle::new();
        cancel.set_cancel_timeout_secs(1);
        client
            .commit_transaction_with_options(
                None,
                None,
                ExecuteOptions::new().timeout_secs(1).cancel(&cancel),
            )
            .await
            .unwrap();
        assert!(timeouts.lock().unwrap()[0].is_some_and(|timeout| {
            timeout > Duration::ZERO && timeout <= Duration::from_secs(1)
        }));
        assert!(client.remaining_request_timeout.is_none());
        assert!(client.cancel_handle.is_none());

        client.rollback_transaction(None, None).await.unwrap();
        assert_eq!(timeouts.lock().unwrap()[1], None);
        cancel.cancel();
        let error = client
            .rollback_transaction_with_options(
                None,
                None,
                ExecuteOptions::new().timeout_secs(1).cancel(&cancel),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            crate::error::Error::OperationCancelledError(_)
        ));
        assert!(client.remaining_request_timeout.is_none());
        assert!(client.cancel_handle.is_none());
        client.save_transaction("next".to_string()).await.unwrap();
        assert_eq!(timeouts.lock().unwrap()[2], None);
    }

    #[tokio::test]
    async fn request_response_timeout_includes_send_time() {
        use crate::token::tokens::{EnvChangeContainer, EnvChangeToken, EnvChangeTokenSubType};

        for operation in ["batch", "reset", "begin", "commit", "rollback"] {
            let tokens = if operation == "reset" {
                vec![
                    Tokens::EnvChange(EnvChangeToken {
                        sub_type: EnvChangeTokenSubType::ResetConnection,
                        change_type: EnvChangeContainer::from((0u32, 0u32)),
                    }),
                    done_no_more(),
                ]
            } else {
                vec![done_no_more()]
            };
            let mut transport = TestTransport::with_tokens(tokens);
            transport.send_delay = Some(Duration::from_millis(750));
            transport.receive_delay = Some(Duration::from_millis(750));
            let read_timeouts = Arc::clone(&transport.receive_timeouts);
            let mut client = create_test_client_with_transport(transport);
            if operation == "reset" {
                client.prepare_reset_connection(false);
            }
            let options = ExecuteOptions::new().timeout_secs(1);
            let started = Instant::now();
            let result = match operation {
                "batch" | "reset" => client
                    .execute(
                        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED".to_string(),
                        options,
                    )
                    .await
                    .map(|_| ()),
                "begin" => {
                    client
                        .begin_transaction_with_options(
                            TransactionIsolationLevel::NoChange,
                            None,
                            options,
                        )
                        .await
                }
                "commit" => {
                    client
                        .commit_transaction_with_options(None, None, options)
                        .await
                }
                "rollback" => {
                    client
                        .rollback_transaction_with_options(None, None, options)
                        .await
                }
                _ => unreachable!(),
            };
            assert!(
                matches!(result, Err(crate::error::Error::TimeoutError(_))),
                "{operation}"
            );
            assert!(
                started.elapsed() < Duration::from_millis(1400),
                "{operation}"
            );
            assert!(
                read_timeouts.lock().unwrap()[0]
                    .is_some_and(|remaining| remaining <= Duration::from_millis(350)),
                "{operation}: sending the request must consume the response budget"
            );
            assert!(client.remaining_request_timeout.is_none());
        }
    }

    #[tokio::test]
    async fn transaction_completion_never_writes_or_reconnects_a_retired_session() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        client.mark_connection_dead();
        for commit in [false, true] {
            let options = ExecuteOptions::new().timeout_secs(1);
            let result = if commit {
                client
                    .commit_transaction_with_options(None, None, options)
                    .await
            } else {
                client
                    .rollback_transaction_with_options(None, None, options)
                    .await
            };
            assert!(matches!(
                result,
                Err(crate::error::Error::ConnectionClosed(_))
            ));
            assert!(sent.lock().unwrap().is_empty());
            assert_eq!(client.connection_recovery_count(), 0);
        }
    }
