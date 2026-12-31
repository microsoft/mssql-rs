// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.


/// Always Encrypted resolves parameter ciphertext from the complete value
/// set before the request is built, which a value that only arrives in later
/// chunks cannot satisfy. The combination is refused rather than silently
/// sent as plaintext.
#[tokio::test]
async fn begin_execute_prepared_rejects_streamed_params_under_always_encrypted() {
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

    let mut client = TdsClient::new(
        AnyTransport::dynamic(TestTransport::new()),
        negotiated_settings,
        crate::connection::execution_context::ExecutionContext::new(),
        ClientContext::with_data_source("tcp:localhost,1433"),
        Vec::new(),
    );

    let mut statement = PreparedStatement::new("INSERT INTO t(v) VALUES (@v)");
    let mut orphaned = None;
    let err = client
        .begin_execute_prepared(
            &mut statement,
            vec![streamed_varbinary("@v")],
            &mut orphaned,
            ExecuteOptions::new().column_encryption(ExecutionColumnEncryptionSetting::Enabled),
        )
        .await
        .expect_err("a streamed value cannot be encrypted");
    assert!(matches!(err, UsageError(_)));
}

/// `write_streamed_chunk` with no active streamed parameter is a usage error.
#[tokio::test]
async fn write_streamed_chunk_without_active_stream_errors() {
    let mut client = create_test_client_with_tokens(vec![]);
    let err = client
        .write_streamed_chunk(&[0x01])
        .await
        .expect_err("no active streamed parameter");
    assert!(matches!(err, UsageError(_)));
}

/// `end_streamed_param` with no active streamed parameter is a usage error.
#[tokio::test]
async fn end_streamed_param_without_active_stream_errors() {
    let mut client = create_test_client_with_tokens(vec![]);
    let err = client
        .end_streamed_param()
        .await
        .expect_err("no active streamed parameter");
    assert!(matches!(err, UsageError(_)));
}

#[tokio::test]
async fn write_streamed_chunk_empty_while_idle_is_usage_error() {
    let mut client = create_test_client_with_tokens(vec![]);
    let err = client
        .write_streamed_chunk(&[])
        .await
        .expect_err("empty chunk while Idle must be a usage error");
    assert!(matches!(err, UsageError(_)));
}

#[tokio::test]
async fn normal_command_blocked_while_streamed_write_active() {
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
        .execute_sp_executesql("SELECT 1".to_string(), vec![], ())
        .await
        .expect_err("normal command must be blocked while streaming");
    assert!(matches!(err, UsageError(_)));
    client.write_streamed_null().unwrap();
    let status = client.end_streamed_param().await.unwrap();
    assert!(matches!(
        status,
        StreamedParamStatus::Complete(
            StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
        )
    ));
}

#[tokio::test]
async fn write_streamed_chunk_resets_timeout_to_configured_budget() {
    let (mut client, _sent) = create_capturing_client(vec![done_no_more()]);
    client
        .begin_sp_executesql(
            "INSERT INTO t(v) VALUES (@v)".to_string(),
            vec![streamed_varbinary("@v")],
            ExecuteOptions::new().timeout_secs(30),
        )
        .await
        .unwrap();
    client.remaining_request_timeout = Some(Duration::from_secs(1));
    client.write_streamed_chunk(&[0x01]).await.unwrap();
    assert_eq!(
        client.remaining_request_timeout,
        Some(Duration::from_secs(30))
    );
    client.remaining_request_timeout = Some(Duration::from_secs(1));
    client.end_streamed_param().await.unwrap();
}

/// Little-endian UTF-16 encoding of `s`, matching how parameter names are
/// written on the wire (length-prefixed unicode).
fn utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// A materialized (send-now) named parameter and a data-at-execution one may
/// be mixed: the materialized value is sent atomically in the RPC prefix and
/// the streamed value follows. Offline analogue of the sparse non-PLP + PLP
/// e2e test. The materialized name precedes the streamed value opener, and
/// the streamed value frames correctly.
#[tokio::test]
async fn streamed_write_mixes_materialized_and_data_at_exec() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

    let materialized = RpcParameter::new(
        Some("@id".into()),
        StatusFlags::NONE,
        SqlType::Int(Some(7)),
    );

    let status = client
        .begin_sp_executesql(
            "INSERT INTO t(id, v) VALUES (@id, @v)".to_string(),
            vec![materialized, streamed_varbinary("@v")],
            (),
        )
        .await
        .unwrap();
    assert!(
        matches!(&status, StreamedParamStatus::NeedData { param_name } if param_name == "@v")
    );

    let value = [0xCDu8; 8];
    client.write_streamed_chunk(&value).await.unwrap();
    assert!(matches!(
        client.end_streamed_param().await.unwrap(),
        StreamedParamStatus::Complete(
            StatementResult::NoRows { .. } | StatementResult::Rows | StatementResult::End
        )
    ));

    let payload = reassemble_sent(&sent.lock().unwrap());

    // The streamed value opener is the last unknown-length sentinel, and the
    // materialized parameter's name is serialized before it.
    let v_pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
    let id_name = utf16le("@id");
    let id_pos = find_last(&payload[..v_pos], &id_name)
        .expect("materialized parameter name must be serialized before the streamed value");
    assert!(id_pos < v_pos, "@id must precede the streamed @v value");

    let mut expected = Vec::new();
    expected.extend_from_slice(&(value.len() as u32).to_le_bytes());
    expected.extend_from_slice(&value);
    expected.extend_from_slice(&PLP_TERMINATOR_BYTES);
    assert_eq!(
        &payload[v_pos + PLP_UNKNOWN_LEN_BYTES.len()..],
        expected.as_slice()
    );
}

#[tokio::test]
async fn streamed_write_resumes_after_deferred_value() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
    let deferred = RpcParameter::new(
        Some("@b".into()),
        StatusFlags::BY_REF_VALUE,
        SqlType::Int(None),
    )
    .into_deferred_data_at_exec()
    .unwrap();
    let mut declaration = String::new();
    deferred
        .write_declaration_entry("@b", &mut declaration)
        .unwrap();
    assert_eq!(declaration, "@b int OUTPUT");
    let status = client
        .begin_sp_executesql(
            "SELECT @a, @b".to_string(),
            vec![streamed_varbinary("@a"), deferred],
            (),
        )
        .await
        .unwrap();
    assert!(matches!(
        &status,
        StreamedParamStatus::NeedData { param_name } if param_name == "@a"
    ));

    client.write_streamed_chunk(&[0xAA, 0xBB]).await.unwrap();
    assert!(matches!(
        client.end_streamed_param().await.unwrap(),
        StreamedParamStatus::NeedData { param_name } if param_name == "@b"
    ));
    assert!(matches!(
        client.write_streamed_chunk(&[0xCD]).await,
        Err(UsageError(_))
    ));
    assert!(matches!(client.write_streamed_null(), Err(UsageError(_))));
    assert!(matches!(
        client.end_streamed_param().await,
        Err(UsageError(_))
    ));
    assert!(matches!(
        client
            .end_streamed_param_with_deferred_value(RpcParameter::new(
                Some("@b".into()),
                StatusFlags::BY_REF_VALUE,
                SqlType::Int(Some(123)),
            ))
            .await
            .unwrap(),
        StreamedParamStatus::Complete(_)
    ));

    let payload = reassemble_sent(&sent.lock().unwrap());
    let plp = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();
    assert!(find_last(&payload[..plp], &utf16le("@a varbinary(max),@b int OUTPUT")).is_some());
    assert_eq!(
        &payload[plp + PLP_UNKNOWN_LEN_BYTES.len()..],
        &[
            2, 0, 0, 0, 0xAA, 0xBB, 0, 0, 0, 0, // chunk and PLP terminator
            0, 1, 0x26, 4, 4, 123, 0, 0, 0, // positional INTN output parameter
        ],
    );
}

#[tokio::test]
async fn mismatched_deferred_value_discards_the_incomplete_rpc() {
    for (name, status) in [("@a", StatusFlags::BY_REF_VALUE), ("@b", StatusFlags::NONE)] {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let marker = RpcParameter::new(
            Some("@b".into()),
            StatusFlags::BY_REF_VALUE,
            SqlType::Int(None),
        )
        .into_deferred_data_at_exec()
        .unwrap();
        client
            .begin_sp_executesql(
                "SELECT @a, @b".into(),
                vec![streamed_varbinary("@a"), marker],
                (),
            )
            .await
            .unwrap();
        assert!(matches!(
            client.end_streamed_param().await.unwrap(),
            StreamedParamStatus::NeedData { param_name } if param_name == "@b"
        ));
        let value = RpcParameter::new(Some(name.into()), status, SqlType::Int(Some(123)));
        assert!(
            matches!(
                client.end_streamed_param_with_deferred_value(value).await,
                Err(UsageError(_))
            ),
            "unexpectedly accepted {name} with status {status:?}"
        );
        assert!(
            sent.lock().unwrap().is_empty(),
            "the incomplete RPC never left the client"
        );
        client.execute("SELECT 1".into(), ()).await.unwrap();
    }
}

#[tokio::test]
async fn unsupported_deferred_vector_retracts_the_partially_sent_rpc() {
    use crate::datatypes::sql_vector::SqlVector;
    use crate::datatypes::sqldatatypes::VectorBaseType;
    use crate::message::messages::PacketStatusFlags;

    let (mut client, sent) = create_capturing_client(vec![done_no_more(), done_no_more()]);
    set_vector_ack(&mut client, Some((1, true)));
    let vector = |value, base| {
        RpcParameter::new(
            Some("@v".into()),
            StatusFlags::NONE,
            SqlType::Vector(value, 2, base),
        )
    };
    let marker = vector(None, VectorBaseType::Float32)
        .into_deferred_data_at_exec()
        .unwrap();
    client
        .begin_sp_executesql(
            "SELECT @lob, @v".into(),
            vec![streamed_varbinary("@lob"), marker],
            (),
        )
        .await
        .unwrap();
    client
        .write_streamed_chunk(&vec![0xAB; 10_000])
        .await
        .unwrap();
    assert!(matches!(
        client.end_streamed_param().await.unwrap(),
        StreamedParamStatus::NeedData { param_name } if param_name == "@v"
    ));
    let prefix_len = sent.lock().unwrap().len();
    assert!(prefix_len > 0);

    let value = vector(
        Some(SqlVector::try_from_f16(vec![1.0, -2.0]).unwrap()),
        VectorBaseType::Float16,
    );
    assert!(matches!(
        client.end_streamed_param_with_deferred_value(value).await,
        Err(crate::error::Error::VectorVersionUnsupported { operation: crate::error::VectorOperation::Parameters, .. })
    ));
    {
        let wire = sent.lock().unwrap();
        let withdrawal = &wire[prefix_len..];
        assert_eq!(withdrawal.len(), PacketWriter::PACKET_HEADER_SIZE);
        assert_eq!(
            withdrawal[1],
            PacketStatusFlags::Eom as u8 | PacketStatusFlags::Ignore as u8
        );
    }
    client.execute("SELECT 1".into(), ()).await.unwrap();
}

#[tokio::test]
async fn deferred_value_cannot_start_streamed_rpc() {
    let (mut client, _sent) = create_capturing_client(Vec::new());
    let deferred = RpcParameter::new(
        Some("@b".into()),
        StatusFlags::NONE,
        SqlType::Int(None),
    )
    .into_deferred_data_at_exec()
    .unwrap();
    let result = client
        .begin_sp_executesql("SELECT @b".to_string(), vec![deferred], ())
        .await;
    assert!(result.is_err());
}

/// After `begin_sp_executesql` parks the message, the streamed state must
/// retain the un-emitted parameters and the collation used to write their
/// TYPE_INFO. Analogue of the read side's pause-state-preserves-collation
/// test.
#[tokio::test]
async fn streamed_write_pause_state_preserves_pending_and_collation() {
    use crate::message::parameters::rpc_parameters::ParameterName;

    let (mut client, _sent) = create_capturing_client(vec![done_no_more()]);
    let expected_collation = client.negotiated_settings.database_collation;

    client
        .begin_sp_executesql(
            "INSERT INTO t(a, b, c) VALUES (@a, @b, @c)".to_string(),
            vec![
                streamed_varbinary("@a"),
                streamed_varbinary("@b"),
                streamed_varbinary("@c"),
            ],
            (),
        )
        .await
        .unwrap();

    match &client.streamed_write_state {
        StreamedWriteState::Active(ctx) => {
            // @a is open for data; @b and @c remain pending, in order.
            assert_eq!(ctx.pending.len(), 2);
            assert_eq!(ctx.pending[0].name, Some(ParameterName::Text("@b".into())));
            assert_eq!(ctx.pending[1].name, Some(ParameterName::Text("@c".into())));
            assert_eq!(ctx.db_collation, expected_collation);
        }
        StreamedWriteState::Idle => panic!("streamed write should be Active after begin"),
    }
}

/// A single chunk larger than the TDS packet payload is split across multiple
/// packets on the wire yet reassembles into one contiguous length-prefixed
/// value. Analogue of multi-packet incremental reads.
#[tokio::test]
async fn streamed_write_large_chunk_spans_multiple_packets() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);

    client
        .begin_sp_executesql(
            "INSERT INTO t(v) VALUES (@v)".to_string(),
            vec![streamed_varbinary("@v")],
            (),
        )
        .await
        .unwrap();

    // Larger than the mock transport's 4096-byte packet so the value must
    // span several TDS packets.
    let big: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    client.write_streamed_chunk(&big).await.unwrap();
    client.end_streamed_param().await.unwrap();

    // The captured stream is more than one packet.
    assert!(
        sent.lock().unwrap().len() > 4096,
        "a 10 KB value must produce multiple TDS packets"
    );

    let payload = reassemble_sent(&sent.lock().unwrap());
    let pos = find_last(&payload, &PLP_UNKNOWN_LEN_BYTES).unwrap();

    let mut expected = Vec::new();
    expected.extend_from_slice(&(big.len() as u32).to_le_bytes());
    expected.extend_from_slice(&big);
    expected.extend_from_slice(&PLP_TERMINATOR_BYTES);
    assert_eq!(
        &payload[pos + PLP_UNKNOWN_LEN_BYTES.len()..],
        expected.as_slice()
    );
}

// ── ResetConnection ENVCHANGE: full client-side state transition (A1/A3) ──

#[cfg(feature = "test-util")]
#[tokio::test]
async fn reset_ack_injection_rejects_unfinished_streamed_write() {
    let mut client = TdsClient::new(
        AnyTransport::network(create_network_transport_with_data(&[])),
        crate::handler::handler_factory::create_test_negotiated_settings_internal(),
        ExecutionContext::new(),
        ClientContext::with_data_source("tcp:localhost,1433"),
        Vec::new(),
    );
    client
        .begin_sp_executesql("SELECT @v".into(), vec![streamed_varbinary("@v")], ())
        .await
        .unwrap();
    assert!(!client.has_open_batch());
    assert!(matches!(
        crate::test_client_support::inject_missing_reset_ack(&mut client),
        Err(UsageError(_))
    ));
}

#[cfg(feature = "test-util")]
#[tokio::test]
async fn reset_ack_injection_suppresses_only_one_ack_and_preserves_other_envchanges() {
    use crate::test_client_support::inject_missing_reset_ack;

    let packet = TestPacketBuilder::new(PacketType::TabularResult)
        .append_bytes(&[
            0xe3, 3, 0, 18, 0, 0, // Reset ACK.
            0xe3, 3, 0, 1, 0, 0, // Database ENVCHANGE.
            0xe3, 3, 0, 18, 0, 0, // A second ACK must pass through.
        ])
        .build();
    let mut client = TdsClient::new(
        AnyTransport::network(create_network_transport_with_data(&packet)),
        crate::handler::handler_factory::create_test_negotiated_settings_internal(),
        ExecutionContext::new(),
        ClientContext::with_data_source("tcp:localhost,1433"),
        Vec::new(),
    );
    let injection = inject_missing_reset_ack(&mut client).unwrap();
    client.prepare_reset_connection(false);
    client.transport.as_writer().note_reset_dispatched();
    let token = client
        .next_response_token(&ParserContext::None(()))
        .await
        .unwrap();
    assert!(matches!(token, Tokens::EnvChange(change)
        if change.sub_type == EnvChangeTokenSubType::Database));
    assert_eq!(injection.suppressed(), 1);
    let token = client
        .next_response_token(&ParserContext::None(()))
        .await
        .unwrap();
    assert!(matches!(token, Tokens::EnvChange(change)
        if change.sub_type == EnvChangeTokenSubType::ResetConnection));
    assert_eq!(injection.suppressed(), 1);
    drop(client);
    assert_eq!(injection.clients_dropped(), 1);
}

fn error_token_with_severity(severity: u8) -> crate::token::tokens::ErrorToken {
    crate::token::tokens::ErrorToken {
        number: 4060,
        state: 1,
        severity,
        message: "test error".to_string(),
        server_name: "test-server".to_string(),
        proc_name: String::new(),
        line_number: 1,
    }
}

/// Longest message SQL Server itself sends, in characters.
const SQL_SERVER_MESSAGE_UNITS: usize = 2_048;

/// A message near the protocol's 65,535-unit limit.
const LONG_ERROR_MESSAGE_UNITS: usize = 60_000;

fn error_token_with_message_units(units: usize) -> crate::token::tokens::ErrorToken {
    crate::token::tokens::ErrorToken {
        message: "x".repeat(units),
        ..error_token_with_severity(16)
    }
}

/// A server-acknowledged connection reset must return the client to its
/// login baseline: session-bound caches emptied and negotiated
/// database/language/collation restored to their login values, so a
/// previous borrower's `USE otherdb` / `SET LANGUAGE` and prepared handles
/// do not leak to the next borrower.
#[tokio::test]
async fn reset_connection_ack_clears_caches_and_restores_login_defaults() {
    use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;
    use crate::token::tokens::{
        EnvChangeContainer, EnvChangeToken, EnvChangeTokenSubType, SqlCollation,
    };

    let mut client = create_test_client_with_tokens(vec![
        Tokens::EnvChange(EnvChangeToken {
            sub_type: EnvChangeTokenSubType::ResetConnection,
            change_type: EnvChangeContainer::from((0u32, 0u32)),
        }),
        done_no_more(),
    ]);

    // Session-bound state a borrower accumulated before the reset.
    client.prepared_handles.insert(sid(1), 55);
    client
        .prepared_param_encryption
        .insert(sid(1), Arc::new(DescribeParameterEncryptionResult::new()));
    client.pending_capture = Some(sid(2));
    client.pending_prepared_param_encryption =
        Some(Arc::new(DescribeParameterEncryptionResult::new()));
    client.negotiated_settings.database = "otherdb".to_string();
    client.negotiated_settings.language = "français".to_string();
    client.negotiated_settings.database_collation = SqlCollation {
        info: 0,
        lcid_language_id: 0x0000,
        col_flags: 0,
        sort_id: 0,
    };

    client.drain_stream().await.unwrap();

    assert!(
        client.prepared_handles.is_empty(),
        "prepared handles belong to the reset session"
    );
    assert!(
        client.prepared_param_encryption.is_empty(),
        "cached AE describe metadata must be dropped"
    );
    assert!(client.pending_capture.is_none());
    assert!(client.pending_prepared_param_encryption.is_none());
    assert_eq!(client.database(), "master", "database reverts to login");
    assert_eq!(client.language(), "us_english", "language reverts to login");
    assert_eq!(
        client.get_collation().lcid_language_id,
        0x0409,
        "collation reverts to login"
    );
}

/// Arming the reset drops the session-bound caches immediately, without a
/// round trip, and leaves the acknowledgement outstanding until the server
/// confirms it on the request that carries the bit.
#[tokio::test]
async fn prepare_reset_connection_clears_caches_and_arms_bit() {
    use crate::message::messages::PacketStatusFlags;
    use crate::token::tokens::{EnvChangeContainer, EnvChangeToken, EnvChangeTokenSubType};

    let (mut client, sent) = create_capturing_client(vec![
        Tokens::EnvChange(EnvChangeToken {
            sub_type: EnvChangeTokenSubType::ResetConnection,
            change_type: EnvChangeContainer::from((0u32, 0u32)),
        }),
        done_no_more(),
    ]);
    client.prepared_handles.insert(sid(1), 55);

    client.prepare_reset_connection(false);

    assert!(
        client.prepared_handles.is_empty(),
        "arming must drop session-bound caches without waiting for the ack"
    );
    assert!(
        client.reset_pending(),
        "the acknowledgement is still outstanding until the server confirms"
    );
    assert!(
        sent.lock().unwrap().is_empty(),
        "arming must not send anything on its own"
    );

    // The next request carries the bit and collects the acknowledgement.
    client
        .execute("SELECT 1".to_string(), ())
        .await
        .expect("the carrying request should succeed");
    client.close_query().await.expect("drain the ack");

    let sent = sent.lock().unwrap();
    assert_eq!(
        sent[1] & PacketStatusFlags::ResetConnection as u8,
        PacketStatusFlags::ResetConnection as u8,
        "the next request must carry the RESETCONNECTION bit in its first packet"
    );
    assert!(
        !client.reset_pending(),
        "the ResetConnection ack must clear the pending flag"
    );
}

/// The fail-at-checkout guarantee: a request that carried the
/// RESETCONNECTION bit and completed without the server's ENVCHANGE ran
/// against a session that was never reset. The client fails that request and
/// marks itself dead so a pool discards the connection instead of handing a
/// dirty session to the next borrower.
#[tokio::test]
async fn unacknowledged_reset_fails_the_carrying_request_and_marks_it_dead() {
    // No ResetConnection ENVCHANGE: the batch just completes.
    let mut client = create_test_client_with_tokens(vec![done_no_more()]);
    client.prepare_reset_connection(false);

    let err = client
        .execute(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED".to_string(),
            (),
        )
        .await
        .expect_err("an unacknowledged reset must fail the carrying request");

    assert!(
        matches!(err, crate::error::Error::ConnectionResetNotAcknowledged),
        "expected ConnectionResetNotAcknowledged, got {err:?}"
    );
    assert!(
        client.is_connection_dead(),
        "the connection must be marked dead so the pool discards it"
    );
    assert!(
        !client.reset_pending(),
        "the failure is reported once; the drain that follows must not repeat it"
    );
}

/// A row-returning carrier fails at its COLMETADATA rather than waiting for
/// the rows to be read: the reset ENVCHANGE precedes everything the request
/// produces, so the first result-set token already proves it never arrived.
#[tokio::test]
async fn unacknowledged_reset_fails_a_row_returning_carrier_at_its_metadata() {
    let mut client = create_test_client_with_tokens(vec![empty_col_metadata(), done_no_more()]);
    client.prepare_reset_connection(false);

    let err = client
        .execute("SELECT 1".to_string(), ())
        .await
        .expect_err("an unacknowledged reset must fail the carrying request");

    assert!(
        matches!(err, crate::error::Error::ConnectionResetNotAcknowledged),
        "expected ConnectionResetNotAcknowledged, got {err:?}"
    );
    assert!(client.is_connection_dead());
}

/// The server's own diagnostic must win over the reset verdict: a request
/// that fails outright tells the caller something more actionable, and the
/// unacknowledged reset is still caught on the next token.
#[tokio::test]
async fn server_error_on_the_carrier_is_not_masked_by_the_reset_verdict() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(error_token_with_severity(16)),
        done_no_more(),
    ]);
    client.prepare_reset_connection(false);

    let err = client
        .execute("SELECT 1".to_string(), ())
        .await
        .expect_err("the server error must surface");

    assert!(
        matches!(err, crate::error::Error::SqlServerError { .. }),
        "the server diagnostic must reach the caller, got {err:?}"
    );
    assert!(
        client.is_connection_dead(),
        "the unacknowledged reset is not lost: the drain that follows the error \
         still condemns the connection"
    );
}

/// The bit is armed on the connection but consumed by the packet writer, so
/// an arm that never reached the wire owes nothing. This is the shape a
/// transparent reconnect leaves behind — the armed bit died with the old
/// transport — and it must never condemn the responses that follow.
#[tokio::test]
async fn armed_reset_that_never_reached_the_wire_condemns_nothing() {
    let mut client = create_test_client_with_tokens(vec![done_no_more()]);
    client.prepare_reset_connection(false);

    client
        .drain_stream()
        .await
        .expect("a response no reset bit was sent on must not be condemned");

    assert!(
        !client.is_connection_dead(),
        "nothing was ever owed, so nothing may be failed"
    );
    assert!(
        client.reset_pending(),
        "the reset is still armed and will ride the next request"
    );
}

#[test]
fn attention_ack_does_not_disprove_reset_for_an_interrupted_request() {
    use crate::connection::transport::network_transport::AttentionSettlement;

    let mut client = create_test_client();
    client.reset_state = ResetAckState::AwaitingAck;
    client.recovery_context.session_recovery_negotiated = true;

    assert!(client.apply_attention_settlement(AttentionSettlement {
        tokens: vec![Tokens::Done(DoneToken {
            status: DoneStatus::ATTN,
            cur_cmd: CurrentCommand::Select,
            row_count: 0,
        })],
        overflowed: false,
        ..Default::default()
    }));
    assert!(!client.is_connection_dead());
    assert!(client.recovery_context.session_recovery_negotiated);
    assert!(client.reset_pending());

    client.settle_abandoned_reset_verification();
    assert!(!client.reset_pending());
    assert!(!client.is_connection_dead());
}

#[tokio::test(start_paused = true)]
async fn observe_response_token_preserves_pending_queued_reset_without_pre_stamp_short_circuit() {
    use crate::connection::transport::network_transport::{NetworkTransport, SmpTransportTemplate};
    use crate::connection::transport::smp::{INITIAL_SMP_WINDOW, SMP_HEADER_SIZE, SmpMultiplexer};
    use crate::core::EncryptionSetting;
    use tokio::io::{AsyncReadExt, duplex};

    let (client_side, mut server) = duplex(256);
    let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
    let sibling_session = mux.open_session().unwrap();
    let ours = mux.open_session().unwrap();
    let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
    server.read_exact(&mut syns).await.unwrap();

    let busy = vec![0xCC; 1024];
    sibling_session
        .send_data_with_hook(&busy, None, None, false, false, || {})
        .await
        .unwrap();
    let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut sib_hdr).await.unwrap();

    let template = SmpTransportTemplate {
        encryption: None,
        packet_size: 512,
        server_spid: 0,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: false,
        data_classification_version: None,
    };
    let transport = NetworkTransport::from_smp_session(ours, &template);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.prepare_reset_connection(false);
    {
        let exec = client.execute("SELECT 1".to_string(), ());
        tokio::pin!(exec);
        assert!(futures::poll!(&mut exec).is_pending());
    }

    // Call `observe_response_token_with_origin(..., false)` directly while the
    // queued RESETCONNECTION start is still `Pending`: `take_settled_reset_dispatched()`
    // must return `None` without advancing to `AwaitingAck`, failing, or consuming
    // the tracking handle.
    client
        .observe_response_token_with_origin(&done_no_more(), false)
        .expect("Pending queued reset must not transition to AwaitingAck or fail");
    assert!(client.reset_pending());
    assert!(!client.is_connection_dead());
    assert_eq!(
        client.transport.as_writer().take_settled_reset_dispatched(),
        None
    );
}

/// Regression: a carrying request whose response is abandoned before a
/// reset verdict must not leave its suspicion behind for the *next* request
/// to answer for. Doing so would mark a healthy connection dead on a token
/// that had nothing to do with the reset.
#[tokio::test]
async fn abandoned_carrier_does_not_condemn_the_next_request() {
    let mut client = create_test_client_with_tokens(vec![done_no_more()]);
    client.prepare_reset_connection(false);

    // Send the carrier but never read its response: the bit is on the wire
    // and no verdict token was observed.
    client
        .send_query_batch(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED".to_string(),
            ().into(),
        )
        .await
        .expect("the carrier is sent");
    assert!(
        client.reset_pending(),
        "precondition: the reset is still outstanding when the response is abandoned"
    );

    // The next, unrelated request must complete normally.
    client
        .execute("SELECT 1".to_string(), ())
        .await
        .expect("an unrelated request must not answer for an abandoned reset");

    assert!(
        !client.is_connection_dead(),
        "the next request must not be charged for a reset it never carried"
    );
    assert!(
        !client.reset_pending(),
        "the abandoned reset is settled, not left outstanding forever"
    );
}

/// The other abandonment shape: the response *was* partially read — a
/// non-verdict token advanced tracking to `AwaitingAck` — and then ended
/// before any token could settle it. Cancellation landing mid-response
/// produces this, and like the never-read case it must not be carried into
/// the next request.
#[tokio::test]
async fn abandoned_carrier_that_reached_awaiting_ack_is_settled_too() {
    // One INFO token, then the stream ends: INFO is not evidence the
    // request ran, so tracking advances to `AwaitingAck` and stops there.
    let mut client = create_test_client_with_tokens(vec![info_token(0, 0, "mid-response")]);
    client.prepare_reset_connection(false);

    client
        .execute(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED".to_string(),
            (),
        )
        .await
        .expect_err("the scripted stream ends before the batch completes");
    assert!(
        !client.is_connection_dead(),
        "an inconclusive token must not condemn the carrier itself"
    );
    assert!(
        client.reset_pending(),
        "precondition: the acknowledgement is still outstanding when the response ends"
    );

    client
        .execute("SELECT 1".to_string(), ())
        .await
        .expect_err("the scripted transport has no tokens left");

    assert!(
        !client.is_connection_dead(),
        "the next request must not be charged for the abandoned reset"
    );
    assert!(
        !client.reset_pending(),
        "the abandoned reset is settled at the start of the next command"
    );
}

/// The settlement above must not fire on the ordinary armed-but-unsent
/// reset: starting a command while a reset is armed is the normal path, and
/// that command is the one that carries the bit.
#[tokio::test]
async fn starting_a_command_leaves_an_unsent_armed_reset_alone() {
    let mut client = create_test_client_with_tokens(vec![
        Tokens::EnvChange(crate::token::tokens::EnvChangeToken {
            sub_type: EnvChangeTokenSubType::ResetConnection,
            change_type: crate::token::tokens::EnvChangeContainer::from((0u32, 0u32)),
        }),
        done_no_more(),
    ]);
    client.prepare_reset_connection(false);

    client
        .execute("SELECT 1".to_string(), ())
        .await
        .expect("the armed reset must still ride this request and be acknowledged");

    assert!(!client.is_connection_dead());
    assert!(
        !client.reset_pending(),
        "the acknowledgement arrived on the carrying request"
    );
}

/// Session recovery supersedes a pending reset: the new login is already at
/// the session defaults and the old bit died with the old transport, so no
/// acknowledgement is coming. Adopting the recovered session must clear the
/// pending reset, or the first response on a healthy new connection would
/// report it as unacknowledged and throw the connection away.
#[tokio::test]
async fn adopting_a_recovered_session_clears_a_pending_reset() {
    // A server error is inconclusive about the reset, and the stream ends
    // there — the shape of a session that errored and then dropped — so the
    // reset is still outstanding when recovery kicks in.
    let mut client =
        create_test_client_with_tokens(vec![Tokens::Error(error_token_with_severity(16))]);
    client.prepare_reset_connection(false);
    let _ = client.execute("SELECT 1".to_string(), ()).await;
    assert!(client.reset_pending());

    client
        .adopt_recovered_session(
            AnyTransport::dynamic(TestTransport::with_tokens(vec![done_no_more()])),
            crate::handler::handler_factory::create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            Vec::new(),
            &[],
        )
        .expect("adopting a recovered session must succeed");

    assert!(
        !client.reset_pending(),
        "a fresh login supersedes the reset it can no longer acknowledge"
    );
    client
        .drain_stream()
        .await
        .expect("the recovered session must serve responses normally");
}

/// A recovered session is a different session — new login, so impersonation
/// and every other session-scoped effect is gone — but its settings block
/// is built fresh and starts counting at zero. The count must therefore be
/// carried forward and advanced, or it moves *backwards* across a reconnect
/// and a per-database cache entry from before the blip can match after it.
#[tokio::test]
async fn adopting_a_recovered_session_advances_the_database_change_count() {
    let mut client = create_test_client_with_tokens(vec![done_no_more()]);
    // Stand in for a session that has already seen some database activity.
    client.negotiated_settings.database_change_count = 7;

    client
        .adopt_recovered_session(
            AnyTransport::dynamic(TestTransport::with_tokens(vec![done_no_more()])),
            crate::handler::handler_factory::create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            Vec::new(),
            &[],
        )
        .expect("adopting a recovered session must succeed");

    assert_eq!(
        client.database_change_count(),
        8,
        "the recovered session must not reuse a count a cache could already hold"
    );
}

/// msodbcsql keeps its case-sensitivity flags on the connection across a
/// recovery, even when the recovered login lands in a case-insensitive
/// database.
#[tokio::test]
async fn adopting_a_recovered_session_keeps_the_case_sensitive_flag() {
    let mut client = create_test_client_with_tokens(vec![done_no_more()]);
    client.negotiated_settings.case_sensitive_collation_seen = true;
    let mut recovered = crate::handler::handler_factory::create_test_negotiated_settings_internal();
    recovered.case_sensitive_collation_seen = false;

    client
        .adopt_recovered_session(
            AnyTransport::dynamic(TestTransport::with_tokens(vec![done_no_more()])),
            recovered,
            ExecutionContext::new(),
            Vec::new(),
            &[],
        )
        .expect("adopting a recovered session must succeed");

    assert!(client.case_sensitive_collation_seen());
}

/// Regression: the cursor RPCs consume their responses via `drain_stream`
/// but never call `begin_command`, so settling only there left a cursor op
/// issued after an abandoned carrier to be condemned on its first token —
/// the exact false positive the settlement exists to prevent. Every cursor
/// entry point does call `check_and_reconnect`, so the settle lives there
/// too. Driven through `check_and_reconnect` directly, which is the shared
/// request boundary the cursor path relies on.
#[tokio::test]
async fn cursor_path_request_boundary_settles_an_abandoned_carrier() {
    let mut client = create_test_client_with_tokens(vec![done_no_more()]);
    client.prepare_reset_connection(false);

    // Send a carrier but never read its response, leaving no reset verdict.
    client
        .send_query_batch(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED".to_string(),
            ().into(),
        )
        .await
        .expect("the carrier is sent");
    assert!(
        client.reset_pending(),
        "precondition: the acknowledgement is outstanding when the response is abandoned"
    );

    // A cursor op's boundary: no `begin_command`, only `check_and_reconnect`.
    client
        .check_and_reconnect(None, None)
        .await
        .expect("the boundary check must not fail");

    assert!(
        !client.reset_pending(),
        "the cursor path's request boundary must settle the abandoned reset"
    );
    assert!(
        !client.is_connection_dead(),
        "a cursor op must not be charged for a reset it never carried"
    );
}

/// Regression: the arm is consumed by `PacketWriter::new` *before* any bytes
/// are written, so a message abandoned during serialization takes it with it
/// while leaving no dispatch record — e.g. a parameter-encoding failure,
/// which propagates without condemning the transport. The connection would
/// then sit in `Armed` forever: nothing carries the bit, so nothing reaches
/// `AwaitingAck`, and the session is silently never reset. The request
/// boundary must put the arm back.
#[tokio::test]
async fn an_arm_lost_with_an_abandoned_message_is_restored_at_the_next_boundary() {
    use crate::message::messages::ResetConnectionMode;

    let mut client = create_test_client_with_tokens(vec![
        Tokens::EnvChange(crate::token::tokens::EnvChangeToken {
            sub_type: EnvChangeTokenSubType::ResetConnection,
            change_type: crate::token::tokens::EnvChangeContainer::from((0u32, 0u32)),
        }),
        done_no_more(),
    ]);
    client.prepare_reset_connection(false);

    // Simulate a message that consumed the arm and was then abandoned before
    // anything reached the wire: the writer's mode is taken, and no dispatch
    // was recorded.
    let taken = client.transport.as_writer().take_reset_mode();
    assert_eq!(
        taken,
        ResetConnectionMode::Reset,
        "precondition: arm consumed"
    );
    assert!(
        !client.transport.as_writer().take_reset_dispatched(),
        "precondition: nothing reached the wire"
    );

    // The next request's boundary must put the arm back on the writer. This
    // is asserted directly rather than via the scripted response: the mock
    // replays its ResetConnection ENVCHANGE unconditionally, so collecting an
    // acknowledgement proves nothing about whether the bit was actually sent.
    client.settle_abandoned_reset_verification();
    assert!(
        client.reset_pending(),
        "the reset is still owed; it must not be silently dropped"
    );
    assert_eq!(
        client.transport.as_writer().take_reset_mode(),
        ResetConnectionMode::Reset,
        "the lost arm must be restored to the writer, or no request ever carries the bit"
    );
    // Put it back for the end-to-end leg (the assertion above consumed it).
    client
        .transport
        .as_writer()
        .set_reset_mode(ResetConnectionMode::Reset);

    // ...so this request actually carries the bit and collects the ack.
    client
        .execute("SELECT 1".to_string(), ())
        .await
        .expect("the re-armed reset must ride this request");
    assert!(
        !client.reset_pending(),
        "the restored arm must have been carried and acknowledged"
    );
    assert!(!client.is_connection_dead());
}

/// The fourth `receive_token` loop — `consume_done_token`, the INSERT BULK
/// preamble's response reader — must reach the same verdict as the other
/// three when the carrier's response lacks the acknowledgement.
#[tokio::test]
async fn unacknowledged_reset_is_caught_in_consume_done_token() {
    let mut client = create_test_client_with_tokens(vec![done_no_more()]);
    client.prepare_reset_connection(false);

    client
        .send_query_batch("SELECT 1".to_string(), ().into())
        .await
        .expect("the carrier is sent");

    let err = client
        .consume_done_token()
        .await
        .expect_err("an unacknowledged reset must fail here too");

    assert!(
        matches!(err, crate::error::Error::ConnectionResetNotAcknowledged),
        "expected ConnectionResetNotAcknowledged, got {err:?}"
    );
    assert!(client.is_connection_dead());
}

/// D3: a server fatal-error token (severity/class ≥ 20) marks the transport
/// known-dead even on a still-open socket, so a pool checkout discards it.
#[test]
fn fatal_error_token_marks_connection_known_dead() {
    let mut client = create_test_client();
    assert!(!client.is_connection_dead());

    let info = client.record_error_token(&error_token_with_severity(FATAL_ERROR_SEVERITY));

    assert_eq!(info.class, FATAL_ERROR_SEVERITY as i32);
    assert!(
        client.is_connection_dead(),
        "a class >= 20 error must mark the connection dead"
    );
}

/// D3 boundary: an error just below the fatal threshold (e.g. a plain
/// severity-16 user error) leaves the connection reusable.
#[test]
fn nonfatal_error_token_leaves_connection_alive() {
    let mut client = create_test_client();

    client.record_error_token(&error_token_with_severity(FATAL_ERROR_SEVERITY - 1));

    assert!(
        !client.is_connection_dead(),
        "a class < 20 error must not mark the connection dead"
    );
}

/// Caller values of the wrapper RPCs are sent unnamed when they follow the
/// `@params` declaration, as msodbcsql sends them.
mod value_binding {
    use super::*;
    use crate::message::parameters::rpc_parameters::ParameterName;
    use crate::datatypes::sql_tvp::{TvpColumnDef, TvpTableData, TvpTypeName};
    use crate::message::parameters::rpc_parameters::RpcEncryptionMetadata;

    /// B_VARCHAR name `@P1`: length 3, then UTF-16LE.
    const NAMED_P1: [u8; 7] = [0x03, b'@', 0, b'P', 0, b'1', 0];
    /// Any B_VARCHAR `@P` name. The SQL text and declaration never put
    /// 0x03 before an `@`.
    const NAMED_P: [u8; 5] = [0x03, b'@', 0, b'P', 0];
    /// Zero-length name, status NONE, INTN(4) = 7. Also a suffix of
    /// [`NAMED_INT_7`], so only meaningful together with `!NAMED_P1`.
    const UNNAMED_INT_7: [u8; 9] = [0x00, 0x00, 0x26, 0x04, 0x04, 7, 0, 0, 0];
    const NAMED_INT_7: [u8; 15] = [
        0x03, b'@', 0, b'P', 0, b'1', 0, 0x00, 0x26, 0x04, 0x04, 7, 0, 0, 0,
    ];
    /// Zero-length name, status NONE, BIGVARBINARY(max) TYPE_INFO.
    const UNNAMED_STREAMED_VARBINARY: [u8; 5] = [0x00, 0x00, 0xA5, 0xFF, 0xFF];

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    fn utf16le(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn int_param(name: &str, value: Option<i32>, flags: StatusFlags) -> RpcParameter {
        RpcParameter::new(Some(name.into()), flags, SqlType::Int(value))
    }

    fn take_sent(sent: &Arc<std::sync::Mutex<Vec<u8>>>) -> Vec<u8> {
        reassemble_sent(&std::mem::take(&mut *sent.lock().unwrap()))
    }

    fn output_token(ordinal: u16, value: i32) -> Tokens {
        let mut token = ae_return_value_token("", ColumnValues::Int(value), None);
        token.param_ordinal = ordinal;
        token.status = crate::token::tokenitems::ReturnValueStatus::OutputParam;
        Tokens::ReturnValue(token)
    }

    /// The `sp_prepexec` `@handle`: RPC ordinal 0.
    fn handle_token(handle: i32) -> Tokens {
        output_token(0, handle)
    }

    fn encrypted(mut parameter: RpcParameter) -> RpcParameter {
        parameter.set_encrypted(
            Some(vec![0xC1, 0xC2, 0xC3]),
            RpcEncryptionMetadata {
                cipher_algorithm_id: 2,
                encryption_type: 1,
                database_id: 5,
                cek_id: 6,
                cek_version: 1,
                cek_md_version: [9; 8],
                normalization_rule_version: 1,
            },
            false,
        );
        parameter
    }

    #[tokio::test]
    async fn sp_executesql_sends_values_unnamed_and_declares_them_by_name() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        client
            .execute_sp_executesql(
                "SELECT @P1".to_string(),
                vec![int_param("@P1", Some(7), StatusFlags::NONE)],
                (),
            )
            .await
            .unwrap();
        let bytes = take_sent(&sent);
        assert!(contains(&bytes, &[0xFF, 0xFF, 10, 0]), "sp_executesql");
        assert!(contains(&bytes, &UNNAMED_INT_7));
        assert!(!contains(&bytes, &NAMED_P1));
        assert!(contains(&bytes, &utf16le("@P1 int")));
    }

    #[tokio::test]
    async fn prepared_execution_sends_prepexec_and_execute_values_unnamed() {
        let (mut client, sent) =
            create_capturing_client(vec![handle_token(55), done_no_more(), done_no_more()]);
        let mut statement = PreparedStatement::new("SELECT @P1");
        let mut orphan = None;
        for proc_id in [13u8, 12] {
            client
                .execute_prepared(
                    &mut statement,
                    vec![int_param("@P1", Some(7), StatusFlags::NONE)],
                    &mut orphan,
                    (),
                )
                .await
                .unwrap();
            client.close_query().await.unwrap();
            let bytes = take_sent(&sent);
            assert!(
                contains(&bytes, &[0xFF, 0xFF, proc_id, 0]),
                "proc {proc_id}"
            );
            assert!(contains(&bytes, &UNNAMED_INT_7), "proc {proc_id}");
            assert!(!contains(&bytes, &NAMED_P1), "proc {proc_id}");
        }
    }

    /// Names supplied in another order than the plan declared them would
    /// bind to the wrong declarations by ordinal.
    #[tokio::test]
    async fn execute_with_values_in_another_order_sends_them_named() {
        let (mut client, sent) =
            create_capturing_client(vec![handle_token(55), done_no_more(), done_no_more()]);
        let mut statement = PreparedStatement::new("SELECT @P1, @P2");
        let mut orphan = None;
        client
            .execute_prepared(
                &mut statement,
                vec![
                    int_param("@P1", Some(7), StatusFlags::NONE),
                    int_param("@P2", Some(8), StatusFlags::NONE),
                ],
                &mut orphan,
                (),
            )
            .await
            .unwrap();
        client.close_query().await.unwrap();
        take_sent(&sent);

        client
            .execute_prepared(
                &mut statement,
                vec![
                    int_param("@P2", Some(8), StatusFlags::NONE),
                    int_param("@P1", Some(7), StatusFlags::NONE),
                ],
                &mut orphan,
                (),
            )
            .await
            .unwrap();
        let bytes = take_sent(&sent);
        assert!(contains(&bytes, &[0xFF, 0xFF, 12, 0]));
        assert!(contains(&bytes, &NAMED_INT_7));
    }

    /// A plan whose declaration is unknown keeps `sp_execute` named.
    #[tokio::test]
    async fn execute_of_a_plan_with_unknown_declaration_sends_values_named() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let id = client.register_prepared_handle_for_test(55);
        let mut statement = PreparedStatement::materialized_for_test("SELECT @P1", id);
        client
            .execute_prepared(
                &mut statement,
                vec![int_param("@P1", Some(7), StatusFlags::NONE)],
                &mut None,
                (),
            )
            .await
            .unwrap();
        let bytes = take_sent(&sent);
        assert!(contains(&bytes, &[0xFF, 0xFF, 12, 0]));
        assert!(contains(&bytes, &NAMED_INT_7));
    }

    #[tokio::test]
    async fn materialized_tvp_is_sent_unnamed() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let tvp = RpcParameter::new(
            Some("@P1".into()),
            StatusFlags::NONE,
            SqlType::Table(
                TvpTypeName::new(Some("dbo".to_string()), "IntList".to_string()),
                Some(TvpTableData::new(
                    vec![TvpColumnDef::new(SqlType::Int(None))],
                    vec![vec![SqlType::Int(Some(5))]],
                )),
            ),
        );
        client
            .execute_sp_executesql("SELECT * FROM @P1".to_string(), vec![tvp], ())
            .await
            .unwrap();
        let bytes = take_sent(&sent);
        assert!(!contains(&bytes, &NAMED_P1));
        assert!(contains(&bytes, &[0x00, 0x00, 0xF3]), "unnamed TVP header");
    }

    #[tokio::test]
    async fn encrypted_values_are_sent_unnamed() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        client
            .execute_sp_executesql(
                "SET @P2 = @P1".to_string(),
                vec![
                    encrypted(int_param("@P1", Some(7), StatusFlags::NONE)),
                    encrypted(int_param("@P2", None, StatusFlags::BY_REF_VALUE)),
                ],
                (),
            )
            .await
            .unwrap();
        let bytes = take_sent(&sent);
        assert!(contains(&bytes, &[0xC1, 0xC2, 0xC3]));
        assert!(!contains(&bytes, &NAMED_P));
    }

    /// The server reports an output bound by ordinal with an empty name and
    /// its RPC ordinal (`@stmt` and `@params` are 0 and 1).
    #[tokio::test]
    async fn sp_executesql_output_is_reported_under_its_declared_name() {
        let (mut client, _sent) =
            create_capturing_client(vec![output_token(3, 8), done_no_more()]);
        client
            .execute_sp_executesql(
                "SET @P2 = @P1 + 1".to_string(),
                vec![
                    int_param("@P1", Some(7), StatusFlags::NONE),
                    int_param("@P2", None, StatusFlags::BY_REF_VALUE),
                ],
                (),
            )
            .await
            .unwrap();
        client.close_query().await.unwrap();
        let values = client.get_return_values();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].param_name, "@P2");
        assert_eq!(values[0].column_metadata.column_name, "@P2");
        assert_eq!(values[0].param_ordinal, 3);
        assert_eq!(values[0].value, ColumnValues::Int(8));

        client.begin_command();
        assert!(client.output_names_by_ordinal.is_empty());
    }

    /// `sp_prepexec` puts three parameters before the values and `sp_execute`
    /// one, so a re-execute reports the same output at a lower ordinal.
    #[tokio::test]
    async fn prepared_output_is_reported_under_its_name_on_prepexec_and_execute() {
        let (mut client, _sent) = create_capturing_client(vec![
            handle_token(55),
            output_token(4, 8),
            done_no_more(),
            output_token(2, 9),
            done_no_more(),
        ]);
        let mut statement = PreparedStatement::new("SET @P2 = @P1 + 1");
        let mut orphan = None;
        for (proc_id, value) in [(13u8, 8), (12, 9)] {
            client
                .execute_prepared(
                    &mut statement,
                    vec![
                        int_param("@P1", Some(value - 1), StatusFlags::NONE),
                        int_param("@P2", None, StatusFlags::BY_REF_VALUE),
                    ],
                    &mut orphan,
                    (),
                )
                .await
                .unwrap();
            client.close_query().await.unwrap();
            let values = client.get_return_values();
            assert_eq!(values.len(), 1, "proc {proc_id}");
            assert_eq!(values[0].param_name, "@P2", "proc {proc_id}");
            assert_eq!(values[0].column_metadata.column_name, "@P2");
            assert_eq!(values[0].value, ColumnValues::Int(value));
        }
    }

    /// Streamed values extend the ordinal map past the materialized ones.
    #[tokio::test]
    async fn streamed_output_is_reported_under_its_declared_name() {
        let (mut client, _sent) =
            create_capturing_client(vec![output_token(3, 8), done_no_more()]);
        let mut streamed = streamed_varbinary("@P2");
        streamed = RpcParameter::data_at_exec(
            streamed.name.take(),
            StatusFlags::BY_REF_VALUE,
            StreamedSqlType::VarBinaryMax,
        );
        client
            .begin_sp_executesql(
                "SELECT @P1, @P2".to_string(),
                vec![int_param("@P1", Some(7), StatusFlags::NONE), streamed],
                (),
            )
            .await
            .unwrap();
        client.end_streamed_param().await.unwrap();
        client.close_query().await.unwrap();
        let values = client.get_return_values();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].param_name, "@P2");
    }

    /// `NeedData` returns each numbered name as given, both when the first
    /// streamed parameter opens and when closing one opens the next, and
    /// each is declared as `@P{n}` on the wire.
    #[tokio::test]
    async fn streamed_numbered_name_is_reported_unrendered() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let streamed = |number| {
            RpcParameter::data_at_exec(
                Some(ParameterName::numbered(number).unwrap()),
                StatusFlags::NONE,
                StreamedSqlType::VarBinaryMax,
            )
        };
        let mut status = client
            .begin_sp_executesql(
                "SELECT @P1, @P2, @P3".to_string(),
                vec![
                    int_param("@P1", Some(7), StatusFlags::NONE),
                    streamed(2),
                    streamed(3),
                ],
                (),
            )
            .await
            .unwrap();
        for expected in [2, 3] {
            let StreamedParamStatus::NeedData { param_name } = status else {
                panic!("expected NeedData for @P{expected}, got {status:?}");
            };
            assert!(
                matches!(param_name, ParameterName::Numbered(n) if n.get() == expected),
                "{param_name:?}"
            );
            assert_eq!(param_name, format!("@P{expected}").as_str());
            client.write_streamed_null().unwrap();
            status = client.end_streamed_param().await.unwrap();
        }
        assert!(matches!(status, StreamedParamStatus::Complete(_)));
        let sent = take_sent(&sent);
        for declared in ["@P2 varbinary(max)", "@P3 varbinary(max)"] {
            assert!(contains(&sent, &utf16le(declared)), "{declared}");
        }
    }

    /// UTF-16LE `@params` declaration of `params`, in the given order.
    fn declaration(params: &[RpcParameter]) -> Vec<u8> {
        let mut declaration = String::new();
        build_parameter_list_string(&params.to_vec(), &mut declaration).unwrap();
        utf16le(&declaration)
    }

    fn unnamed_int(value: i32) -> Vec<u8> {
        let mut bytes = vec![0x00, 0x00, 0x26, 0x04, 0x04];
        bytes.extend_from_slice(&value.to_le_bytes());
        bytes
    }

    fn position(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap_or_else(|| panic!("{needle:02X?} was not sent"))
    }

    fn pending_names(client: &TdsClient) -> Vec<String> {
        match &client.streamed_write_state {
            StreamedWriteState::Active(ctx) => ctx
                .pending
                .iter()
                .filter_map(|p| p.name.as_ref().map(ToString::to_string))
                .collect(),
            StreamedWriteState::Idle => Vec::new(),
        }
    }

    fn varbinary_value(name: &str, byte: u8) -> RpcParameter {
        RpcParameter::new(
            Some(name.into()),
            StatusFlags::NONE,
            SqlType::VarBinaryMax(Some(vec![byte])),
        )
    }

    /// Drives every streamed parameter of a parked RPC with one chunk each,
    /// returning the parameters in the order they were opened.
    async fn stream_each(
        client: &mut TdsClient,
        mut status: StreamedParamStatus,
        mut prepared: Option<(&mut PreparedStatement, &mut Option<StatementId>)>,
    ) -> Vec<String> {
        let mut opened = Vec::new();
        while let StreamedParamStatus::NeedData { param_name } = status {
            let param_name = param_name.into_string();
            let marker = 0xA0 + param_name.as_bytes()[2] - b'0';
            client.write_streamed_chunk(&[marker; 4]).await.unwrap();
            opened.push(param_name);
            status = match prepared.as_mut() {
                Some((statement, orphan)) => client
                    .end_execute_prepared_param(statement, orphan)
                    .await
                    .unwrap(),
                None => client.end_streamed_param().await.unwrap(),
            };
        }
        assert!(matches!(status, StreamedParamStatus::Complete(_)));
        opened
    }

    /// Materialized values before, between and after streamed ones keep
    /// their positions in the declaration and on the wire.
    #[tokio::test]
    async fn streamed_values_first_middle_and_last_are_sent_in_caller_order() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let status = client
            .begin_sp_executesql(
                "SELECT @P0, @P1, @P2, @P3, @P4, @P5".to_string(),
                vec![
                    int_param("@P0", Some(77), StatusFlags::NONE),
                    streamed_varbinary("@P1"),
                    int_param("@P2", Some(2), StatusFlags::NONE),
                    streamed_varbinary("@P3"),
                    int_param("@P4", Some(4), StatusFlags::NONE),
                    streamed_varbinary("@P5"),
                ],
                (),
            )
            .await
            .unwrap();
        assert_eq!(pending_names(&client), ["@P2", "@P3", "@P4", "@P5"]);
        let opened = stream_each(&mut client, status, None).await;
        assert_eq!(opened, ["@P1", "@P3", "@P5"]);

        let bytes = take_sent(&sent);
        assert!(contains(
            &bytes,
            &declaration(&[
                int_param("@P0", None, StatusFlags::NONE),
                streamed_varbinary("@P1"),
                int_param("@P2", None, StatusFlags::NONE),
                streamed_varbinary("@P3"),
                int_param("@P4", None, StatusFlags::NONE),
                streamed_varbinary("@P5"),
            ])
        ));
        let order = [
            position(&bytes, &unnamed_int(77)),
            position(&bytes, &[0xA1; 4]),
            position(&bytes, &unnamed_int(2)),
            position(&bytes, &[0xA3; 4]),
            position(&bytes, &unnamed_int(4)),
            position(&bytes, &[0xA5; 4]),
        ];
        assert!(order.is_sorted(), "{order:?}");
        assert!(!contains(&bytes, &NAMED_P));
    }

    /// ADO 50084: a scalar execute and a parameter array reuse the streamed
    /// `sp_prepexec` plan by ordinal.
    #[tokio::test]
    async fn streamed_prepexec_plan_binds_later_scalar_and_array_values_in_order() {
        let (mut client, sent) = create_capturing_client(vec![
            handle_token(9),
            done_no_more(),
            done_no_more(),
            batch_done_in_proc(1),
            batch_done_proc(true, false),
            batch_done_in_proc(1),
            batch_done_proc(false, false),
        ]);
        let mut statement = PreparedStatement::new("INSERT INTO t(s, n) VALUES (@P1, @P2)");
        let mut orphan = None;
        let status = client
            .begin_execute_prepared(
                &mut statement,
                vec![
                    streamed_varbinary("@P1"),
                    int_param("@P2", Some(1), StatusFlags::NONE),
                ],
                &mut orphan,
                (),
            )
            .await
            .unwrap();
        stream_each(&mut client, status, Some((&mut statement, &mut orphan))).await;
        client.close_query().await.unwrap();
        let bytes = take_sent(&sent);
        assert!(contains(&bytes, &[0xFF, 0xFF, 13, 0]));
        assert!(contains(
            &bytes,
            &declaration(&[
                streamed_varbinary("@P1"),
                int_param("@P2", None, StatusFlags::NONE)
            ])
        ));
        assert!(position(&bytes, &[0xA1; 4]) < position(&bytes, &unnamed_int(1)));

        let row = |byte: u8, n: i32| {
            vec![
                varbinary_value("@P1", byte),
                int_param("@P2", Some(n), StatusFlags::NONE),
            ]
        };
        client
            .execute_prepared(&mut statement, row(0xBB, 2), &mut orphan, ())
            .await
            .unwrap();
        client.close_query().await.unwrap();
        let bytes = take_sent(&sent);
        assert!(contains(&bytes, &[0xFF, 0xFF, 12, 0]));
        assert!(contains(&bytes, &unnamed_int(2)));
        assert!(!contains(&bytes, &NAMED_P), "binds by ordinal");

        let result = client
            .execute_prepared_batch(
                &mut statement,
                vec![Ok((0, row(42, 7))), Ok((1, row(43, 8)))],
                &mut orphan,
                (),
            )
            .await
            .unwrap();
        assert_eq!(result.rows.len(), 2);
        let bytes = take_sent(&sent);
        assert!(
            !contains(&bytes, &[0xFF, 0xFF, 11, 0]),
            "the array reuses the streamed plan rather than sp_prepare"
        );
        assert!(contains(
            &bytes,
            &[0x00, 0x00, 0x26, 0x04, 0x04, 9, 0, 0, 0]
        ));
        let varbinary = position(&bytes, &UNNAMED_STREAMED_VARBINARY);
        assert!(varbinary < position(&bytes, &unnamed_int(7)));
    }

    /// An output after a streamed value takes its caller-position ordinal.
    #[tokio::test]
    async fn output_after_a_streamed_value_is_reported_under_its_declared_name() {
        let (mut client, _sent) =
            create_capturing_client(vec![output_token(3, 8), done_no_more()]);
        client
            .begin_sp_executesql(
                "SET @P2 = 8".to_string(),
                vec![
                    streamed_varbinary("@P1"),
                    int_param("@P2", None, StatusFlags::BY_REF_VALUE),
                ],
                (),
            )
            .await
            .unwrap();
        assert_eq!(client.output_names_by_ordinal, [(3, ParameterName::Text("@P2".into()))]);
        client.end_streamed_param().await.unwrap();
        client.close_query().await.unwrap();
        let values = client.get_return_values();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].param_name, "@P2");
        assert_eq!(values[0].value, ColumnValues::Int(8));
    }

    /// An output between two streamed values keeps its caller ordinal on the
    /// `sp_prepexec` and on the `sp_execute` that reuses the plan.
    #[tokio::test]
    async fn prepared_output_between_streamed_values_keeps_its_ordinal() {
        let (mut client, sent) = create_capturing_client(vec![
            handle_token(55),
            output_token(4, 8),
            done_no_more(),
            output_token(2, 9),
            done_no_more(),
        ]);
        let mut statement = PreparedStatement::new("SET @P2 = 8");
        let mut orphan = None;
        for (proc_id, ordinal, value) in [(13u8, 4u16, 8), (12, 2, 9)] {
            let status = client
                .begin_execute_prepared(
                    &mut statement,
                    vec![
                        streamed_varbinary("@P1"),
                        int_param("@P2", None, StatusFlags::BY_REF_VALUE),
                        streamed_varbinary("@P3"),
                    ],
                    &mut orphan,
                    (),
                )
                .await
                .unwrap();
            assert_eq!(
                client.output_names_by_ordinal,
                [(ordinal, ParameterName::Text("@P2".into()))],
                "proc {proc_id}"
            );
            let opened =
                stream_each(&mut client, status, Some((&mut statement, &mut orphan))).await;
            assert_eq!(opened, ["@P1", "@P3"]);
            client.close_query().await.unwrap();
            let bytes = take_sent(&sent);
            assert!(
                contains(&bytes, &[0xFF, 0xFF, proc_id, 0]),
                "proc {proc_id}"
            );
            assert!(!contains(&bytes, &NAMED_P), "proc {proc_id}");
            let values = client.get_return_values();
            assert_eq!(values.len(), 1, "proc {proc_id}");
            assert_eq!(values[0].param_name, "@P2", "proc {proc_id}");
            assert_eq!(values[0].value, ColumnValues::Int(value));
        }
    }

    /// Values after the first streamed one are validated before anything is
    /// sent, including one that only fails once encoded.
    #[tokio::test]
    async fn invalid_value_after_a_streamed_one_is_rejected_before_anything_is_sent() {
        let (mut client, sent) = create_capturing_client(vec![]);
        let long_name = format!("@{}", "x".repeat(300));
        let over_encoded = RpcParameter::new(
            Some("@P2".into()),
            StatusFlags::NONE,
            SqlType::Variant(Box::new(SqlType::Varchar(
                Some(SqlString::new(
                    "\u{65E5}".repeat(8001).into_bytes(),
                    crate::datatypes::sql_string::EncodingType::Utf8,
                )),
                8000,
            ))),
        );
        for trailing in [
            RpcParameter::new(None, StatusFlags::NONE, SqlType::Int(Some(7))),
            int_param(&long_name, Some(7), StatusFlags::NONE),
            over_encoded,
        ] {
            let error = client
                .begin_sp_executesql(
                    "SELECT 1".to_string(),
                    vec![streamed_varbinary("@P1"), trailing],
                    (),
                )
                .await
                .expect_err("an invalid value is refused at begin");
            assert!(
                matches!(error, UsageError(_) | Error::EncodedValueTooLong { .. }),
                "{error}"
            );
            assert!(sent.lock().unwrap().is_empty());
            assert!(matches!(
                client.streamed_write_state,
                StreamedWriteState::Idle
            ));
        }
    }

    /// A lossy narrow value written after a resume still marks the message.
    #[tokio::test]
    async fn code_page_loss_after_a_streamed_value_is_reported() {
        for (text, lossy) in [("abc", false), ("\u{65E5}", true)] {
            let (mut client, _sent) = create_capturing_client(vec![done_no_more()]);
            client
                .begin_sp_executesql(
                    "SELECT @P1, @P2".to_string(),
                    vec![
                        streamed_varbinary("@P1"),
                        RpcParameter::new(
                            Some("@P2".into()),
                            StatusFlags::NONE,
                            SqlType::Varchar(
                                Some(SqlString::from_utf8_string(text.to_string())),
                                10,
                            ),
                        ),
                    ],
                    (),
                )
                .await
                .unwrap();
            client.end_streamed_param().await.unwrap();
            assert_eq!(client.take_code_page_conversion_loss(), lossy, "{text}");
        }
    }

    /// Cancelling mid-stream never sends the values after the open one.
    #[tokio::test]
    async fn cancel_with_values_after_the_open_stream_withdraws_them() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more(), done_no_more()]);
        client
            .begin_sp_executesql(
                "SELECT @P1, @P2".to_string(),
                vec![
                    streamed_varbinary("@P1"),
                    int_param("@P2", Some(0x5A5A_5A5A), StatusFlags::NONE),
                ],
                (),
            )
            .await
            .unwrap();
        client
            .write_streamed_chunk(&vec![0xABu8; 10_000])
            .await
            .unwrap();
        client.cancel_streamed_write().await;
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
        assert!(!client.is_connection_dead());
        let wire = sent.lock().unwrap().clone();
        assert!(!contains(&wire, &unnamed_int(0x5A5A_5A5A)));

        client
            .execute_sp_executesql(
                "SELECT @P1".to_string(),
                vec![int_param("@P1", Some(7), StatusFlags::NONE)],
                (),
            )
            .await
            .unwrap();
        let wire = sent.lock().unwrap().clone();
        assert!(!contains(&wire, &unnamed_int(0x5A5A_5A5A)));
    }

    /// A value written after a resume can span packets.
    #[tokio::test]
    async fn values_after_a_resume_survive_packet_boundaries() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let text: String = (0..3000)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let status = client
            .begin_sp_executesql(
                "SELECT @P1, @P2, @P3".to_string(),
                vec![
                    streamed_varbinary("@P1"),
                    RpcParameter::new(
                        Some("@P2".into()),
                        StatusFlags::NONE,
                        SqlType::NVarchar(
                            Some(SqlString::from_utf8_string(text.clone())),
                            4000,
                        ),
                    ),
                    streamed_varbinary("@P3"),
                ],
                (),
            )
            .await
            .unwrap();
        assert!(matches!(status, StreamedParamStatus::NeedData { .. }));
        let first = vec![0xA1u8; 9_000];
        let last = vec![0xA3u8; 9_000];
        client.write_streamed_chunk(&first).await.unwrap();
        client.end_streamed_param().await.unwrap();
        let packets_after_resume = sent.lock().unwrap().len();
        assert!(packets_after_resume > 0, "earlier packets already left");
        client.write_streamed_chunk(&last).await.unwrap();
        client.end_streamed_param().await.unwrap();

        let bytes = take_sent(&sent);
        let order = [
            position(&bytes, &first),
            position(&bytes, &utf16le(&text)),
            position(&bytes, &last),
        ];
        assert!(order.is_sorted(), "{order:?}");
    }

    /// Every way of closing a streamed value (empty XML, NULL) is followed
    /// directly by the next value, including a TVP.
    #[tokio::test]
    async fn every_streamed_close_is_followed_by_the_next_value() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let tvp = RpcParameter::new(
            Some("@P4".into()),
            StatusFlags::NONE,
            SqlType::Table(
                TvpTypeName::new(Some("dbo".to_string()), "IntList".to_string()),
                Some(TvpTableData::new(
                    vec![TvpColumnDef::new(SqlType::Int(None))],
                    vec![vec![SqlType::Int(Some(5))]],
                )),
            ),
        );
        let status = client
            .begin_sp_executesql(
                "SELECT @P1, @P2, @P3, @P4".to_string(),
                vec![
                    streamed_xml("@P1"),
                    int_param("@P2", Some(2), StatusFlags::NONE),
                    streamed_varbinary("@P3"),
                    tvp,
                ],
                (),
            )
            .await
            .unwrap();
        assert!(
            matches!(&status, StreamedParamStatus::NeedData { param_name } if param_name == "@P1")
        );
        let status = client.end_streamed_param().await.unwrap();
        assert!(
            matches!(&status, StreamedParamStatus::NeedData { param_name } if param_name == "@P3")
        );
        client.write_streamed_null().unwrap();
        assert!(matches!(
            client.end_streamed_param().await.unwrap(),
            StreamedParamStatus::Complete(_)
        ));

        let bytes = take_sent(&sent);
        let mut empty_xml = PLP_UNKNOWN_LEN_BYTES.to_vec();
        empty_xml.extend_from_slice(&[2, 0, 0, 0, 0xFF, 0xFE]);
        empty_xml.extend_from_slice(&PLP_TERMINATOR_BYTES);
        empty_xml.extend_from_slice(&unnamed_int(2));
        assert!(contains(&bytes, &empty_xml), "XML closes, then @P2");
        let mut null_then_tvp = PLP_NULL_BYTES.to_vec();
        null_then_tvp.extend_from_slice(&[0x00, 0x00, 0xF3]);
        assert!(
            contains(&bytes, &null_then_tvp),
            "NULL closes, then the TVP"
        );
        assert!(!contains(&bytes, &NAMED_P));
    }

    /// A streamed RPC with an encrypted output is refused before it is built.
    #[tokio::test]
    async fn streamed_rpc_with_an_encrypted_output_is_refused() {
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
        let mut client = TdsClient::new(
            AnyTransport::dynamic(TestTransport::new()),
            negotiated_settings,
            crate::connection::execution_context::ExecutionContext::new(),
            ClientContext::with_data_source("tcp:localhost,1433"),
            Vec::new(),
        );
        let error = client
            .begin_sp_executesql(
                "SET @P2 = 1".to_string(),
                vec![
                    streamed_varbinary("@P1"),
                    encrypted(int_param("@P2", None, StatusFlags::BY_REF_VALUE)),
                ],
                ExecuteOptions::new()
                    .column_encryption(ExecutionColumnEncryptionSetting::Enabled),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, UsageError(_)), "{error}");
        assert!(client.output_names_by_ordinal.is_empty());
        assert!(matches!(
            client.streamed_write_state,
            StreamedWriteState::Idle
        ));
    }

    /// The CEK of an encrypted output is retained under its name, so the
    /// name is restored before the lookup.
    #[test]
    fn encrypted_output_bound_by_ordinal_decrypts() {
        use crate::security::encryption::{AeadAes256CbcHmacSha256, ColumnEncryptionType};
        let mut client = create_test_client();
        client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;
        let cek = [0x2a_u8; 32];
        insert_test_cek(&mut client, "@P2", cek.to_vec());
        // The ODBC driver records its output names as ordinals.
        client.output_names_by_ordinal = vec![(3, ParameterName::numbered(2).unwrap())];
        let cipher = AeadAes256CbcHmacSha256::new(&cek)
            .unwrap()
            .encrypt(&987_654_i64.to_le_bytes(), ColumnEncryptionType::Randomized)
            .unwrap();
        let mut token =
            ae_return_value_token("", ColumnValues::Bytes(cipher), Some(ae_crypto_metadata()));
        token.param_ordinal = 3;

        let value = client.finalize_return_value(token).unwrap();

        assert_eq!(value.param_name, "@P2");
        assert_eq!(value.column_metadata.column_name, "@P2");
        assert_eq!(value.value, ColumnValues::Int(987_654));
    }

    #[tokio::test]
    async fn unnamed_value_is_rejected_before_anything_is_sent() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        let error = client
            .execute_sp_executesql(
                "SELECT 1".to_string(),
                vec![RpcParameter::new(
                    None,
                    StatusFlags::NONE,
                    SqlType::Int(Some(7)),
                )],
                (),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, UsageError(_)), "{error}");
        assert!(sent.lock().unwrap().is_empty());
    }

    /// Cursor RPCs skip `begin_command`, so the reset that drops their
    /// predecessor's output values must also drop its output names.
    #[tokio::test]
    async fn cursor_rpc_after_an_unnamed_output_keeps_its_own_names() {
        use crate::connection::cursor_ops::CursorClient;

        let (mut client, _sent) =
            create_capturing_client(vec![done_no_more(), output_token(3, 9), done_no_more()]);
        client
            .execute_sp_executesql(
                "SET @P2 = @P1".to_string(),
                vec![
                    int_param("@P1", Some(7), StatusFlags::NONE),
                    int_param("@P2", None, StatusFlags::BY_REF_VALUE),
                ],
                (),
            )
            .await
            .unwrap();
        assert_eq!(client.output_names_by_ordinal, [(3, ParameterName::Text("@P2".into()))]);

        client.cursor_close(1, None, None).await.unwrap();

        let values = client.get_return_values();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].param_name, "");
        assert_eq!(values[0].column_metadata.column_name, "");
    }

    #[tokio::test]
    async fn stored_procedure_values_keep_their_names() {
        let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
        client
            .execute_stored_procedure(
                "dbo.p".to_string(),
                None,
                Some(vec![int_param("@P1", Some(7), StatusFlags::NONE)]),
                (),
            )
            .await
            .unwrap();
        assert!(contains(&take_sent(&sent), &NAMED_INT_7));
    }
}
