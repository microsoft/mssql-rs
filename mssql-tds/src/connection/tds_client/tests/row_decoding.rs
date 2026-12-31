// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.


/// A decode failure in a synchronous column pull ends a `Continue` walk like
/// one on the async path: a sql_variant whose base type byte is not a type.
#[tokio::test]
async fn a_decode_failure_in_try_read_row_column_ends_the_walk() {
    let column = crate::query::metadata::ColumnMetadata {
        user_type: 0,
        flags: 0,
        type_info: crate::datatypes::sqldatatypes::TypeInfo::var_len(
            TdsDataType::SsVariant,
            8009,
        )
        .unwrap(),
        data_type: TdsDataType::SsVariant,
        column_name: "variant".to_string(),
        multi_part_name: None,
        crypto_metadata: None,
    };
    let metadata = Arc::new(ColMetadataToken {
        column_count: 1,
        columns: vec![column],
        cek_table: Vec::new(),
    });
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend_from_slice(&6_u32.to_le_bytes());
    payload.extend_from_slice(&[0x01, 0]);
    payload.extend_from_slice(&42_i32.to_le_bytes());
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    client.batch_error_mode = BatchErrorMode::Continue;
    client.execution_context.set_has_open_batch(true);

    assert_eq!(
        client.try_next_row_cursor().unwrap(),
        CursorPoll::Ready(true)
    );
    let result = client.try_read_row_column(0);
    assert!(
        matches!(&result, Err(e) if !matches!(e, UsageError(_))),
        "expected a decode failure, got {result:?}"
    );
    assert!(!client.has_open_batch());
    assert!(client.is_connection_dead());
}

#[tokio::test]
async fn sync_cursor_decodes_buffered_sql_variant_with_base_type() {
    let column = crate::query::metadata::ColumnMetadata {
        user_type: 0,
        flags: 0,
        type_info: crate::datatypes::sqldatatypes::TypeInfo::var_len(
            TdsDataType::SsVariant,
            8009,
        )
        .unwrap(),
        data_type: TdsDataType::SsVariant,
        column_name: "variant".to_string(),
        multi_part_name: None,
        crypto_metadata: None,
    };
    let metadata = Arc::new(ColMetadataToken {
        column_count: 1,
        columns: vec![column],
        cek_table: Vec::new(),
    });
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend_from_slice(&6_u32.to_le_bytes());
    payload.extend_from_slice(&[TdsDataType::Int4 as u8, 0]);
    payload.extend_from_slice(&42_i32.to_le_bytes());
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;

    assert_eq!(
        client.try_next_row_cursor().unwrap(),
        CursorPoll::Ready(true)
    );
    assert_eq!(
        client.try_read_row_column(0).unwrap(),
        CursorPoll::Ready(CursorColumn::Value {
            value: ColumnValues::Int(42),
            variant_base: Some(TdsDataType::Int4),
        })
    );
}

#[tokio::test]
async fn buffered_row_poll_completes_without_parking_cursor_state() {
    let expected = [0x1234_5678_i32, -42_i32];
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend(expected.iter().flat_map(|value| value.to_le_bytes()));
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(int_column_metadata(expected.len()));
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(expected.len());

    assert_eq!(
        client.try_next_buffered_row_into(&mut writer).unwrap(),
        BufferedRowPoll::Complete
    );
    assert_eq!(
        writer.take_row(),
        expected
            .into_iter()
            .map(ColumnValues::Int)
            .collect::<Vec<_>>()
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));
}

#[tokio::test]
async fn buffered_prefix_capture_leaves_and_consumes_complete_plp() {
    let metadata = mixed_lob_metadata(2);
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend_from_slice(&10_i32.to_le_bytes());
    payload.extend_from_slice(&20_i32.to_le_bytes());
    payload.extend_from_slice(&4_i64.to_le_bytes());
    payload.extend_from_slice(&4_u32.to_le_bytes());
    payload.extend_from_slice(&[b'o', 0, b'k', 0]);
    payload.extend_from_slice(&0_u32.to_le_bytes());
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    assert_eq!(client.current_result_bufferable_prefix_len(), Some(2));
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(2);

    assert_eq!(
        client
            .try_next_buffered_row_prefix_into(2, &mut writer)
            .unwrap(),
        BufferedRowPoll::Complete
    );
    assert_eq!(
        writer.take_row(),
        vec![ColumnValues::Int(10), ColumnValues::Int(20)]
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::RowPaused(ref state) if state.next_column_index == 2
    ));

    let mut bytes = [0_u8; 4];
    let CursorPoll::Ready(Some(chunk)) =
        client.try_read_row_plp_complete(2, &mut bytes).unwrap()
    else {
        panic!("complete buffered PLP should not require async continuation");
    };
    assert_eq!(bytes, [b'o', 0, b'k', 0]);
    assert_eq!(chunk.read, 4);
    assert!(chunk.reached_end);
}

#[tokio::test]
async fn buffered_prefix_capture_updates_the_remaining_timeout() {
    // Needs a trailing PLP column so `prefix_len` (the PLP column's
    // index) is a valid buffered-prefix boundary; the prefix itself
    // only touches the leading int column.
    let metadata = mixed_lob_metadata(1);
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend_from_slice(&42_i32.to_le_bytes());
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    client.remaining_request_timeout = Some(Duration::from_secs(30));
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(1);

    assert_eq!(
        client
            .try_next_buffered_row_prefix_into(1, &mut writer)
            .unwrap(),
        BufferedRowPoll::Complete
    );
    assert!(client.remaining_request_timeout.unwrap() < Duration::from_secs(30));
}

#[tokio::test]
async fn buffered_prefix_capture_propagates_a_column_decode_error() {
    // An invalid `IntN` length byte makes the underlying buffered decoder
    // return a `ProtocolError`, which must propagate out of
    // `try_next_buffered_row_prefix_into` instead of being swallowed. A
    // trailing PLP column makes column 0's index a valid prefix boundary.
    let mut columns = vec![crate::query::metadata::ColumnMetadata {
        user_type: 0,
        flags: 0,
        type_info: crate::datatypes::sqldatatypes::TypeInfo::var_len(
            crate::datatypes::sqldatatypes::TdsDataType::IntN,
            4,
        )
        .unwrap(),
        data_type: crate::datatypes::sqldatatypes::TdsDataType::IntN,
        column_name: "c0".to_string(),
        multi_part_name: None,
        crypto_metadata: None,
    }];
    columns.extend(mixed_lob_metadata(0).columns.iter().cloned());
    let metadata = Arc::new(ColMetadataToken {
        column_count: u16::try_from(columns.len()).unwrap(),
        columns,
        cek_table: vec![],
    });
    let payload = vec![0xff, TokenType::Row as u8, 3];
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(1);

    let error = client
        .try_next_buffered_row_prefix_into(1, &mut writer)
        .unwrap_err();
    assert!(matches!(error, crate::error::Error::ProtocolError(_)));
}

#[tokio::test]
async fn buffered_prefix_capture_continues_across_packets() {
    let metadata = mixed_lob_metadata(2);
    let second_value = 20_i32.to_le_bytes();
    let mut first_payload = vec![0xff, TokenType::Row as u8];
    first_payload.extend_from_slice(&10_i32.to_le_bytes());
    first_payload.extend_from_slice(&second_value[..2]);
    let mut first = TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut second =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut stream = first.continuation().append_bytes(&first_payload).build();
    stream.extend_from_slice(
        &second
            .append_bytes(&second_value[2..])
            .append_bytes(&(-1_i64).to_le_bytes())
            .build(),
    );
    let mut transport = create_network_transport_with_data(&stream);
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(2);

    assert_eq!(
        client
            .try_next_buffered_row_prefix_into(2, &mut writer)
            .unwrap(),
        BufferedRowPoll::Partial
    );
    client.finish_row_prefix_into(2, &mut writer).await.unwrap();
    assert_eq!(
        writer.take_row(),
        vec![ColumnValues::Int(10), ColumnValues::Int(20)]
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::RowPaused(ref state) if state.next_column_index == 2
    ));
}

/// Sets up `client` positioned at a buffered `[int, int, PLP]` row with
/// `client.try_next_buffered_row_prefix_into(2, writer)` already run, so
/// `active_row_read_state` is `RowPaused` right before the PLP column.
async fn positioned_before_buffered_plp_column(
    plp_payload: &[u8],
) -> (TdsClient, crate::datatypes::row_writer::DefaultRowWriter) {
    let metadata = mixed_lob_metadata(2);
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend_from_slice(&10_i32.to_le_bytes());
    payload.extend_from_slice(&20_i32.to_le_bytes());
    payload.extend_from_slice(plp_payload);
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(2);
    assert_eq!(
        client
            .try_next_buffered_row_prefix_into(2, &mut writer)
            .unwrap(),
        BufferedRowPoll::Complete
    );
    (client, writer)
}

#[tokio::test]
async fn cursor_column_begins_a_buffered_plp_stream_when_length_is_known() {
    // Known-length header (4) + a complete chunk + terminator, all already
    // buffered: `try_read_row_column` must open a real `PlpStreaming`
    // cursor from bytes alone, without waiting on async I/O.
    let mut plp_payload = Vec::new();
    plp_payload.extend_from_slice(&4_i64.to_le_bytes());
    plp_payload.extend_from_slice(&4_u32.to_le_bytes());
    plp_payload.extend_from_slice(&[b'o', 0, b'k', 0]);
    plp_payload.extend_from_slice(&0_u32.to_le_bytes());
    let (mut client, _writer) = positioned_before_buffered_plp_column(&plp_payload).await;

    let result = client.try_read_row_column(2).unwrap();
    assert!(matches!(
        result,
        CursorPoll::Ready(CursorColumn::PlpStreaming { .. })
    ));
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::PlpPaused(_)
    ));
}

#[tokio::test]
async fn cursor_column_reports_null_for_a_buffered_plp_sentinel() {
    // `SQL_PLP_NULL` (all bits set) means the PLP column itself is NULL on
    // the wire; `try_read_row_column` must report it as a plain NULL value
    // without ever entering the `PlpPaused` streaming state.
    let plp_payload = (-1_i64).to_le_bytes();
    let (mut client, _writer) = positioned_before_buffered_plp_column(&plp_payload).await;

    let result = client.try_read_row_column(2).unwrap();
    assert!(matches!(
        result,
        CursorPoll::Ready(CursorColumn::Value {
            value: ColumnValues::Null,
            variant_base: None,
        })
    ));
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));
}

#[tokio::test]
async fn try_read_active_plp_chunk_reads_a_buffered_chunk_and_updates_the_timeout() {
    let mut plp_payload = Vec::new();
    plp_payload.extend_from_slice(&4_i64.to_le_bytes());
    plp_payload.extend_from_slice(&4_u32.to_le_bytes());
    plp_payload.extend_from_slice(&[b'o', 0, b'k', 0]);
    plp_payload.extend_from_slice(&0_u32.to_le_bytes());
    let (mut client, _writer) = positioned_before_buffered_plp_column(&plp_payload).await;
    assert!(matches!(
        client.try_read_row_column(2).unwrap(),
        CursorPoll::Ready(CursorColumn::PlpStreaming { .. })
    ));
    client.remaining_request_timeout = Some(Duration::from_secs(30));

    let mut out = [0_u8; 4];
    let CursorPoll::Ready(chunk) = client.try_read_active_plp_chunk(&mut out).unwrap() else {
        panic!("the whole chunk was already buffered");
    };
    assert_eq!(out, [b'o', 0, b'k', 0]);
    assert_eq!(chunk.read, 4);
    assert!(chunk.reached_end);
    assert!(client.remaining_request_timeout.unwrap() < Duration::from_secs(30));
}

#[tokio::test]
async fn plp_chunk_into_appends_only_payload_to_uninitialized_storage() {
    use std::mem::MaybeUninit;
    use tokio::io::ReadBuf;

    for buffered in [true, false] {
        for length in [4_i64, -2] {
            let mut wire = length.to_le_bytes().to_vec();
            wire.extend_from_slice(&[1, 0, 0, 0, b'o']);
            wire.extend_from_slice(&[3, 0, 0, 0, 0, b'k', 0]);
            wire.extend_from_slice(&[0; 4]);
            let (mut client, _writer) = positioned_before_buffered_plp_column(&wire).await;
            assert!(matches!(
                client.try_read_row_column(2).unwrap(),
                CursorPoll::Ready(CursorColumn::PlpStreaming { .. })
            ));
            let mut storage = [MaybeUninit::uninit(); 8];
            storage[5..].fill(MaybeUninit::new(0xcc));
            let mut out = ReadBuf::uninit(&mut storage);
            out.put_slice(&[42]);
            let chunk = if buffered {
                let CursorPoll::Ready(chunk) =
                    client.try_read_active_plp_chunk_into(&mut out).unwrap()
                else {
                    panic!("both PLP chunks were buffered");
                };
                chunk
            } else {
                client.read_active_plp_chunk_into(&mut out).await.unwrap()
            };
            assert_eq!(chunk.read, 4);
            assert_eq!(chunk.total_read, 4);
            assert_eq!(chunk.known_total, (length == 4).then_some(4));
            assert!(chunk.reached_end);
            assert_eq!(out.filled(), &[42, b'o', 0, b'k', 0]);
            // SAFETY: the tail was initialized to the sentinel before the read.
            assert_eq!(unsafe { storage[5..].assume_init_ref() }, &[0xcc; 3]);
        }
    }
}

#[tokio::test]
async fn plp_chunk_into_full_buffer_still_consumes_the_terminator() {
    use tokio::io::ReadBuf;

    for buffered in [true, false] {
        let (mut client, _writer) = positioned_before_buffered_plp_column(&[0; 12]).await;
        assert!(matches!(
            client.try_read_row_column(2).unwrap(),
            CursorPoll::Ready(CursorColumn::PlpStreaming { .. })
        ));
        let mut storage = [0; 2];
        let mut out = ReadBuf::new(&mut storage);
        out.put_slice(b"AB");
        let chunk = if buffered {
            let CursorPoll::Ready(chunk) = client.try_read_active_plp_chunk_into(&mut out).unwrap()
            else {
                panic!("the PLP header was buffered");
            };
            chunk
        } else {
            client.read_active_plp_chunk_into(&mut out).await.unwrap()
        };
        assert_eq!(out.filled(), b"AB");
        assert_eq!(chunk.read, 0);
        assert_eq!(chunk.total_read, 0);
        assert!(chunk.reached_end);
    }
}

#[tokio::test]
async fn try_read_active_plp_chunk_defers_when_the_socket_has_no_more_data_yet() {
    // The chunk header is only partially buffered and the peer stays
    // connected without sending more, so `try_read_buffered_plp` must fall
    // through its "no more data yet" branch and report `Pending` rather
    // than blocking or erroring.
    let metadata = mixed_lob_metadata(2);
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend_from_slice(&10_i32.to_le_bytes());
    payload.extend_from_slice(&20_i32.to_le_bytes());
    payload.extend_from_slice(&4_i64.to_le_bytes()); // known-length PLP header
    payload.extend_from_slice(&[0, 0]); // partial chunk-length header only
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_live_peer(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(2);
    assert_eq!(
        client
            .try_next_buffered_row_prefix_into(2, &mut writer)
            .unwrap(),
        BufferedRowPoll::Complete
    );
    assert!(matches!(
        client.try_read_row_column(2).unwrap(),
        CursorPoll::Ready(CursorColumn::PlpStreaming { .. })
    ));

    let mut out = [0_u8; 4];
    assert_eq!(
        client.try_read_active_plp_chunk(&mut out).unwrap(),
        CursorPoll::Pending
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::PlpPaused(_)
    ));
}

#[tokio::test]
async fn try_read_row_plp_complete_reports_a_buffered_null_column() {
    // The PLP header itself carries `SQL_PLP_NULL`, distinct from the
    // NBCROW null-bitmap null path exercised elsewhere.
    let plp_payload = (-1_i64).to_le_bytes();
    let (mut client, _writer) = positioned_before_buffered_plp_column(&plp_payload).await;

    let mut out = [0_u8; 4];
    assert_eq!(
        client.try_read_row_plp_complete(2, &mut out).unwrap(),
        CursorPoll::Ready(None)
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));
}

#[tokio::test]
async fn try_read_row_plp_complete_is_pending_without_the_full_chunk() {
    // Only the 8-byte known-length header is buffered; the chunk header
    // and payload haven't arrived yet, so the client must defer instead
    // of erroring or fabricating a result.
    let plp_payload = 4_i64.to_le_bytes();
    let (mut client, _writer) = positioned_before_buffered_plp_column(&plp_payload).await;

    let mut out = [0_u8; 4];
    assert_eq!(
        client.try_read_row_plp_complete(2, &mut out).unwrap(),
        CursorPoll::Pending
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::RowPaused(ref state) if state.next_column_index == 2
    ));
}

#[tokio::test]
async fn try_read_row_plp_complete_leaves_row_paused_when_more_columns_remain() {
    // With a plain int column after the PLP column, completing the PLP
    // value from buffered bytes must keep the row parked instead of
    // dropping to `Idle`.
    let metadata = mixed_lob_metadata_with_int_suffix(2, 1);
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend_from_slice(&10_i32.to_le_bytes());
    payload.extend_from_slice(&20_i32.to_le_bytes());
    payload.extend_from_slice(&4_i64.to_le_bytes());
    payload.extend_from_slice(&4_u32.to_le_bytes());
    payload.extend_from_slice(&[b'o', 0, b'k', 0]);
    payload.extend_from_slice(&0_u32.to_le_bytes());
    payload.extend_from_slice(&30_i32.to_le_bytes());
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(4);
    assert_eq!(
        client
            .try_next_buffered_row_prefix_into(2, &mut writer)
            .unwrap(),
        BufferedRowPoll::Complete
    );

    let mut out = [0_u8; 4];
    let CursorPoll::Ready(Some(chunk)) = client.try_read_row_plp_complete(2, &mut out).unwrap()
    else {
        panic!("complete buffered PLP should not require async continuation");
    };
    assert_eq!(out, [b'o', 0, b'k', 0]);
    assert_eq!(chunk.read, 4);
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::RowPaused(ref state) if state.next_column_index == 3
    ));
}

#[tokio::test]
async fn read_row_column_drains_an_open_plp_stream_before_the_next_column() {
    let metadata = mixed_lob_metadata_with_int_suffix(2, 1);
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend_from_slice(&10_i32.to_le_bytes());
    payload.extend_from_slice(&20_i32.to_le_bytes());
    payload.extend_from_slice(&4_i64.to_le_bytes());
    payload.extend_from_slice(&4_u32.to_le_bytes());
    payload.extend_from_slice(&[b'o', 0, b'k', 0]);
    payload.extend_from_slice(&0_u32.to_le_bytes());
    payload.extend_from_slice(&30_i32.to_le_bytes());
    let mut packet = TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport = create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(2);
    assert_eq!(
        client
            .try_next_buffered_row_prefix_into(2, &mut writer)
            .unwrap(),
        BufferedRowPoll::Complete
    );
    assert!(matches!(
        client.try_read_row_column(2).unwrap(),
        CursorPoll::Ready(CursorColumn::PlpStreaming { .. })
    ));

    assert_eq!(
        client.read_row_column(3).await.unwrap(),
        CursorColumn::Value {
            value: ColumnValues::Int(30),
            variant_base: None,
        }
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));
}

#[tokio::test]
async fn read_row_column_reports_a_failed_plp_drain_without_resuming_the_row() {
    let metadata = mixed_lob_metadata_with_int_suffix(0, 1);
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
    transport
        .resume_results
        .push_back(RowReadResult::RowWritten);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(Arc::clone(&metadata));
    client.active_row_read_state = ActiveRowReadState::PlpPaused(Box::new(PlpPauseState {
        row_pause_state: RowPauseState {
            next_column_index: 1,
            metadata,
            nbc_null_bitmap: None,
            decryptor: None,
        },
        plp_stream,
    }));

    let error = client.read_row_column(1).await.unwrap_err();
    assert!(
        matches!(
            &error,
            crate::error::Error::ProtocolError(message) if message.contains("no progress")
        ),
        "expected the drain's own error, got {error:?}"
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));
}

#[tokio::test]
async fn try_finish_row_into_completes_a_fully_buffered_row() {
    let expected = [11_i32, 22_i32];
    let mut payload = vec![0xff];
    payload.extend(expected.iter().flat_map(|value| value.to_le_bytes()));
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    // Force a packet read so the int columns are already buffered before
    // `try_finish_row_into` runs its synchronous, buffer-only pass.
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.active_row_read_state = ActiveRowReadState::RowPaused(RowPauseState {
        next_column_index: 0,
        metadata: int_column_metadata(expected.len()),
        nbc_null_bitmap: None,
        decryptor: None,
    });
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(expected.len());

    assert!(client.try_finish_row_into(&mut writer).unwrap());
    assert_eq!(
        writer.take_row(),
        expected
            .into_iter()
            .map(ColumnValues::Int)
            .collect::<Vec<_>>()
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));
}

#[tokio::test]
async fn next_row_into_uses_buffered_dispatch() {
    let expected = [0x1234_5678_i32, -42_i32];
    let mut payload = vec![0xff, TokenType::Row as u8];
    payload.extend(expected.iter().flat_map(|value| value.to_le_bytes()));
    let mut packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut transport =
        create_network_transport_with_data(&packet.append_bytes(&payload).build());
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(int_column_metadata(expected.len()));
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(expected.len());

    assert!(client.next_row_into(&mut writer).await.unwrap());
    assert_eq!(
        writer.take_row(),
        expected
            .into_iter()
            .map(ColumnValues::Int)
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn next_row_into_continues_a_partial_buffered_row() {
    let expected = [0x1234_5678_i32, -42_i32];
    let second = expected[1].to_le_bytes();
    let mut first_payload = vec![0xff, TokenType::Row as u8];
    first_payload.extend_from_slice(&expected[0].to_le_bytes());
    first_payload.extend_from_slice(&second[..2]);
    let mut first = TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut second_packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut stream = first.continuation().append_bytes(&first_payload).build();
    stream.extend_from_slice(&second_packet.append_bytes(&second[2..]).build());
    let mut transport = create_network_transport_with_data(&stream);
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(int_column_metadata(expected.len()));
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(expected.len());

    assert!(client.next_row_into(&mut writer).await.unwrap());
    assert_eq!(
        writer.take_row(),
        expected
            .into_iter()
            .map(ColumnValues::Int)
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn buffered_row_poll_parks_only_an_incomplete_row() {
    let expected = [0x1234_5678_i32, -42_i32];
    let second = expected[1].to_le_bytes();
    let mut first_payload = vec![0xff, TokenType::Row as u8];
    first_payload.extend_from_slice(&expected[0].to_le_bytes());
    first_payload.extend_from_slice(&second[..2]);
    let mut first = TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut second_packet =
        TestPacketBuilder::new(crate::message::messages::PacketType::TabularResult);
    let mut stream = first.continuation().append_bytes(&first_payload).build();
    stream.extend_from_slice(&second_packet.append_bytes(&second[2..]).build());
    let mut transport = create_network_transport_with_data(&stream);
    assert_eq!(transport.read_byte().await.unwrap(), 0xff);
    let mut client = create_test_client_with_any_transport(AnyTransport::network(transport));
    client.current_metadata = Some(int_column_metadata(expected.len()));
    client.current_result_set_has_been_read_till_end = false;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(expected.len());

    assert_eq!(
        client.try_next_buffered_row_into(&mut writer).unwrap(),
        BufferedRowPoll::Partial
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::RowPaused(ref state) if state.next_column_index == 1
    ));
    client.finish_row_into(&mut writer).await.unwrap();
    assert_eq!(
        writer.take_row(),
        expected
            .into_iter()
            .map(ColumnValues::Int)
            .collect::<Vec<_>>()
    );
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));
}

#[test]
fn sync_cursor_pending_leaves_cursor_state_untouched() {
    let mut client = create_test_client();
    client.current_metadata = Some(int_column_metadata(1));
    client.current_result_set_has_been_read_till_end = false;

    assert_eq!(client.try_next_row_cursor().unwrap(), CursorPoll::Pending);
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));

    client.active_row_read_state = ActiveRowReadState::RowPaused(RowPauseState {
        next_column_index: 0,
        metadata: int_column_metadata(1),
        nbc_null_bitmap: None,
        decryptor: None,
    });
    assert_eq!(client.try_read_row_column(0).unwrap(), CursorPoll::Pending);
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::RowPaused(ref state) if state.next_column_index == 0
    ));
}

#[test]
fn sync_cursor_ready_preserves_explicit_zero_timeout() {
    let metadata = int_column_metadata(1);
    let mut transport = TestTransport::new();
    transport.sync_header_available = true;
    transport.sync_columns.push_back(ColumnValues::Int(42));
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(metadata);
    client.current_result_set_has_been_read_till_end = false;
    client.remaining_request_timeout = Some(Duration::ZERO);

    assert_eq!(
        client.try_next_row_cursor().unwrap(),
        CursorPoll::Ready(true)
    );
    assert_eq!(
        client.try_read_row_column(0).unwrap(),
        CursorPoll::Ready(CursorColumn::Value {
            value: ColumnValues::Int(42),
            variant_base: None,
        })
    );
    assert_eq!(client.remaining_request_timeout, Some(Duration::ZERO));
}

#[test]
fn sync_cursor_defers_cancelled_operations_without_consuming_state() {
    let metadata = int_column_metadata(1);
    let mut transport = TestTransport::new();
    transport.sync_header_available = true;
    transport.sync_columns.push_back(ColumnValues::Int(42));
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(Arc::clone(&metadata));
    client.current_result_set_has_been_read_till_end = false;
    let cancellation = CancelHandle::new();
    client.cancel_handle = Some(cancellation.child_handle());
    cancellation.cancel();

    assert_eq!(client.try_next_row_cursor().unwrap(), CursorPoll::Pending);
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));

    client.active_row_read_state = ActiveRowReadState::RowPaused(RowPauseState {
        next_column_index: 0,
        metadata,
        nbc_null_bitmap: None,
        decryptor: None,
    });
    assert_eq!(client.try_read_row_column(0).unwrap(), CursorPoll::Pending);
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::RowPaused(ref state) if state.next_column_index == 0
    ));
}

#[test]
fn try_read_active_plp_chunk_defers_when_cancelled() {
    let mut client = create_test_client();
    let cancellation = CancelHandle::new();
    client.cancel_handle = Some(cancellation.child_handle());
    cancellation.cancel();

    let mut out = [0_u8; 4];
    assert_eq!(
        client.try_read_active_plp_chunk(&mut out).unwrap(),
        CursorPoll::Pending
    );
}

#[test]
fn try_read_active_plp_chunk_errors_without_an_active_stream() {
    let mut client = create_test_client();
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));

    let mut out = [0_u8; 4];
    let error = client.try_read_active_plp_chunk(&mut out).unwrap_err();
    assert!(matches!(error, UsageError(_)));
}

#[test]
fn row_writer_finish_is_limited_to_non_plp_results() {
    let mut client = create_test_client();
    assert!(!client.current_result_supports_row_into());
    assert!(!client.buffered_row_support());
    assert_eq!(client.current_result_bufferable_prefix_len(), None);

    client.current_metadata = Some(int_column_metadata(1));
    assert!(client.current_result_supports_row_into());
    assert!(client.buffered_row_support());
    assert!(client.buffered_row_support());

    let column = crate::query::metadata::ColumnMetadata {
        user_type: 0,
        flags: 0,
        type_info: crate::datatypes::sqldatatypes::TypeInfo::partial_len(
            crate::datatypes::sqldatatypes::TdsDataType::BigVarBinary,
            usize::from(u16::MAX),
            None,
        )
        .unwrap(),
        data_type: crate::datatypes::sqldatatypes::TdsDataType::BigVarBinary,
        column_name: "payload".to_string(),
        multi_part_name: None,
        crypto_metadata: None,
    };
    client.current_metadata = Some(Arc::new(ColMetadataToken {
        column_count: 1,
        columns: vec![column],
        cek_table: vec![],
    }));
    assert!(!client.current_result_supports_row_into());
    assert!(!client.buffered_row_support());
    assert_eq!(client.current_result_bufferable_prefix_len(), None);
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(1);
    assert_eq!(
        client.try_next_buffered_row_into(&mut writer).unwrap(),
        BufferedRowPoll::Pending
    );
}

#[test]
fn prefix_eligibility_requires_inline_columns_and_no_encryption() {
    let mut client = create_test_client();
    client.current_metadata = Some(mixed_lob_metadata(2));
    assert_eq!(client.current_result_bufferable_prefix_len(), Some(2));

    client.current_metadata = Some(mixed_lob_metadata(0));
    assert_eq!(client.current_result_bufferable_prefix_len(), None);

    let mut encrypted = mixed_lob_metadata(2).as_ref().clone();
    encrypted.columns[0].crypto_metadata = Some(ae_crypto_metadata());
    client.current_metadata = Some(Arc::new(encrypted));
    assert_eq!(client.current_result_bufferable_prefix_len(), None);
}

#[test]
fn buffered_cursor_edge_states_preserve_the_async_fallback_contract() {
    let mut client = create_test_client();
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(2);

    assert!(client.try_next_row_cursor().is_err());
    assert!(client.try_next_buffered_row_into(&mut writer).is_err());

    let metadata = int_column_metadata(2);
    client.current_metadata = Some(Arc::clone(&metadata));
    client.current_result_set_has_been_read_till_end = true;
    assert_eq!(
        client.try_next_row_cursor().unwrap(),
        CursorPoll::Ready(false)
    );
    assert_eq!(
        client.try_next_buffered_row_into(&mut writer).unwrap(),
        BufferedRowPoll::Exhausted
    );

    client.current_result_set_has_been_read_till_end = false;
    client.active_row_read_state = ActiveRowReadState::RowPaused(RowPauseState {
        next_column_index: 1,
        metadata,
        nbc_null_bitmap: None,
        decryptor: None,
    });
    assert_eq!(client.try_next_row_cursor().unwrap(), CursorPoll::Pending);
    assert_eq!(
        client.try_next_buffered_row_into(&mut writer).unwrap(),
        BufferedRowPoll::Pending
    );
    assert_eq!(
        client.try_read_row_column(0).unwrap(),
        CursorPoll::Ready(CursorColumn::AlreadyConsumed)
    );
    assert!(client.try_read_row_column(2).is_err());
    assert_eq!(client.try_read_row_column(1).unwrap(), CursorPoll::Pending);
    assert!(!client.try_finish_row_into(&mut writer).unwrap());

    let cancellation = CancelHandle::new();
    client.cancel_handle = Some(cancellation.child_handle());
    cancellation.cancel();
    assert!(!client.try_finish_row_into(&mut writer).unwrap());
    client.cancel_handle = None;

    client.active_row_read_state = ActiveRowReadState::Idle;
    assert!(client.try_finish_row_into(&mut writer).is_err());

    client.active_row_read_state = ActiveRowReadState::RowPaused(RowPauseState {
        next_column_index: 0,
        metadata: int_column_metadata(3),
        nbc_null_bitmap: None,
        decryptor: None,
    });
    assert_eq!(client.try_read_row_column(1).unwrap(), CursorPoll::Pending);
}

#[tokio::test]
async fn finish_row_into_rejects_non_resumable_state() {
    let mut client = create_test_client();
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(1);

    assert!(client.finish_row_into(&mut writer).await.is_err());
    assert!(matches!(
        client.active_row_read_state,
        ActiveRowReadState::Idle
    ));
}

#[tokio::test]
async fn finish_row_into_handles_transport_outcomes() {
    fn paused() -> RowPauseState {
        RowPauseState {
            next_column_index: 0,
            metadata: int_column_metadata(1),
            nbc_null_bitmap: None,
            decryptor: None,
        }
    }

    let mut complete_transport = TestTransport::new();
    complete_transport
        .resume_results
        .push_back(RowReadResult::RowWritten);
    let mut complete = create_test_client_with_transport(complete_transport);
    complete.active_row_read_state = ActiveRowReadState::RowPaused(paused());
    complete.remaining_request_timeout = Some(Duration::from_secs(1));
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(1);
    complete.finish_row_into(&mut writer).await.unwrap();
    assert!(matches!(
        complete.active_row_read_state,
        ActiveRowReadState::Idle
    ));

    let mut paused_transport = TestTransport::new();
    paused_transport
        .resume_results
        .push_back(RowReadResult::RowPaused(paused()));
    let mut still_paused = create_test_client_with_transport(paused_transport);
    still_paused.active_row_read_state = ActiveRowReadState::RowPaused(paused());
    assert!(still_paused.finish_row_into(&mut writer).await.is_err());
    assert!(matches!(
        still_paused.active_row_read_state,
        ActiveRowReadState::RowPaused(_)
    ));

    let mut token_transport = TestTransport::new();
    token_transport
        .resume_results
        .push_back(RowReadResult::Token(done_no_more()));
    let mut token = create_test_client_with_transport(token_transport);
    token.active_row_read_state = ActiveRowReadState::RowPaused(paused());
    assert!(token.finish_row_into(&mut writer).await.is_err());

    let mut failed = create_test_client();
    failed.active_row_read_state = ActiveRowReadState::RowPaused(paused());
    assert!(failed.finish_row_into(&mut writer).await.is_err());
}

#[tokio::test]
async fn finish_row_prefix_into_handles_transport_outcomes() {
    fn paused_at(next_column_index: usize) -> RowPauseState {
        RowPauseState {
            next_column_index,
            metadata: int_column_metadata(2),
            nbc_null_bitmap: None,
            decryptor: None,
        }
    }

    const PREFIX_LEN: usize = 1;
    let mut writer = crate::datatypes::row_writer::DefaultRowWriter::new(2);

    // `RowPaused` at the requested prefix boundary succeeds.
    let mut ok_transport = TestTransport::new();
    ok_transport
        .resume_results
        .push_back(RowReadResult::RowPaused(paused_at(PREFIX_LEN)));
    let mut ok = create_test_client_with_transport(ok_transport);
    ok.active_row_read_state = ActiveRowReadState::RowPaused(paused_at(0));
    ok.finish_row_prefix_into(PREFIX_LEN, &mut writer)
        .await
        .unwrap();
    assert!(matches!(
        ok.active_row_read_state,
        ActiveRowReadState::RowPaused(ref state) if state.next_column_index == PREFIX_LEN
    ));

    // `RowPaused` at a different column than requested is a protocol error.
    let mut wrong_column_transport = TestTransport::new();
    wrong_column_transport
        .resume_results
        .push_back(RowReadResult::RowPaused(paused_at(0)));
    let mut wrong_column = create_test_client_with_transport(wrong_column_transport);
    wrong_column.active_row_read_state = ActiveRowReadState::RowPaused(paused_at(0));
    assert!(matches!(
        wrong_column
            .finish_row_prefix_into(PREFIX_LEN, &mut writer)
            .await,
        Err(crate::error::Error::ProtocolError(_))
    ));
    assert!(matches!(
        wrong_column.active_row_read_state,
        ActiveRowReadState::RowPaused(ref state) if state.next_column_index == 0
    ));

    // Decoding the whole row instead of stopping at the prefix is also an error.
    let mut whole_row_transport = TestTransport::new();
    whole_row_transport
        .resume_results
        .push_back(RowReadResult::RowWritten);
    let mut whole_row = create_test_client_with_transport(whole_row_transport);
    whole_row.active_row_read_state = ActiveRowReadState::RowPaused(paused_at(0));
    assert!(matches!(
        whole_row
            .finish_row_prefix_into(PREFIX_LEN, &mut writer)
            .await,
        Err(crate::error::Error::ProtocolError(_))
    ));

    // Pausing at a PLP header before reaching the requested prefix is an error.
    let plp_metadata = mixed_lob_metadata(2);
    let Some((Some(plp_stream), _used)) =
        crate::datatypes::decoder::PlpColumnStream::try_begin_buffered(
            &plp_metadata.columns[2],
            &4_u64.to_le_bytes(),
        )
        .unwrap()
    else {
        panic!("a known-length PLP header must yield a started stream");
    };
    let plp_pause = PlpPauseState {
        row_pause_state: paused_at(2),
        plp_stream,
    };
    let mut plp_transport = TestTransport::new();
    plp_transport
        .resume_results
        .push_back(RowReadResult::PlpPaused(plp_pause));
    let mut plp = create_test_client_with_transport(plp_transport);
    plp.active_row_read_state = ActiveRowReadState::RowPaused(paused_at(0));
    assert!(matches!(
        plp.finish_row_prefix_into(PREFIX_LEN, &mut writer).await,
        Err(crate::error::Error::ProtocolError(_))
    ));
    assert!(matches!(
        plp.active_row_read_state,
        ActiveRowReadState::PlpPaused(_)
    ));

    // A control token in place of a row is a protocol error.
    let mut token_transport = TestTransport::new();
    token_transport
        .resume_results
        .push_back(RowReadResult::Token(done_no_more()));
    let mut token = create_test_client_with_transport(token_transport);
    token.active_row_read_state = ActiveRowReadState::RowPaused(paused_at(0));
    assert!(matches!(
        token.finish_row_prefix_into(PREFIX_LEN, &mut writer).await,
        Err(crate::error::Error::ProtocolError(_))
    ));

    // A transport failure propagates and aborts any pending prepare capture.
    let mut failed = create_test_client();
    failed.active_row_read_state = ActiveRowReadState::RowPaused(paused_at(0));
    assert!(
        failed
            .finish_row_prefix_into(PREFIX_LEN, &mut writer)
            .await
            .is_err()
    );
}

// ── PLP streaming lifecycle contract tests ──

#[tokio::test]
async fn plp_read_bytes_no_active_stream_errors() {
    let mut client = create_test_client();
    let mut buf = [0u8; 4];

    // With no PLP stream positioned this is a sequencing error, not EOF:
    // an `Ok(0)` here would be indistinguishable from an exhausted stream.
    let err = client
        .read_active_plp_chunk(&mut buf)
        .await
        .expect_err("read with no active PLP stream must error");

    assert!(
        matches!(err, UsageError(_)),
        "expected UsageError, got {err:?}"
    );
}

#[test]
fn plp_reached_end_returns_true_when_no_stream_active() {
    let client = create_test_client();

    assert!(client.active_plp_reached_end());
}

#[tokio::test]
async fn read_row_column_carries_stream_collation_on_plp_variant() {
    // When resuming to a PLP column, the fixed stream collation must ride on
    // the `CursorColumn::PlpStreaming` variant so callers get it atomically
    // with the "this is a PLP column" signal, without a separate lookup.
    let collation = SqlCollation {
        info: 0x0409,
        lcid_language_id: 0x0409,
        col_flags: 0,
        sort_id: 52,
    };
    let metadata = crate::query::metadata::ColumnMetadata {
        user_type: 0,
        flags: 0,
        type_info: crate::datatypes::sqldatatypes::TypeInfo::partial_len(
            crate::datatypes::sqldatatypes::TdsDataType::BigVarChar,
            0xFFFF,
            Some(collation),
        )
        .unwrap(),
        data_type: crate::datatypes::sqldatatypes::TdsDataType::BigVarChar,
        column_name: "c1".to_string(),
        multi_part_name: None,
        crypto_metadata: None,
    };
    let mut reader = TestTransport::with_packet_data((-2_i64).to_le_bytes().to_vec());
    let plp_stream = crate::datatypes::decoder::PlpColumnStream::begin(&metadata, &mut reader)
        .await
        .unwrap()
        .unwrap();
    let row_metadata = Arc::new(ColMetadataToken {
        column_count: 1,
        columns: vec![metadata.clone()],
        cek_table: vec![],
    });
    let inner_pause_state = RowPauseState {
        next_column_index: 1,
        metadata: Arc::clone(&row_metadata),
        nbc_null_bitmap: None,
        decryptor: None,
    };

    // The mock replays this `PlpPaused` result from `resume_row_into`, so the
    // cursor takes the branch that builds `PlpStreaming { collation }`.
    let mut transport = TestTransport::new();
    transport
        .resume_results
        .push_back(RowReadResult::PlpPaused(PlpPauseState {
            row_pause_state: inner_pause_state,
            plp_stream,
        }));

    let mut client = create_test_client_with_transport(transport);
    client.active_row_read_state = ActiveRowReadState::RowPaused(RowPauseState {
        next_column_index: 0,
        metadata: row_metadata,
        nbc_null_bitmap: None,
        decryptor: None,
    });

    let outcome = client.read_row_column(0).await.unwrap();
    assert_eq!(
        outcome,
        CursorColumn::PlpStreaming {
            collation: Some(collation)
        },
        "PLP stream collation must ride on the variant"
    );
}

#[test]
fn plp_helpers_treat_non_plp_row_pause_as_no_active_stream() {
    let mut client = create_test_client();
    client.active_row_read_state = ActiveRowReadState::RowPaused(RowPauseState {
        next_column_index: 1,
        metadata: Arc::new(ColMetadataToken::default()),
        nbc_null_bitmap: None,
        decryptor: None,
    });

    assert!(client.active_plp_reached_end());
}

#[tokio::test]
async fn next_row_into_rejects_active_pull_cursor_row() {
    // A row parked by the pull cursor (`next_row_cursor`) must not be
    // silently drained by the push path. Mixing the two would discard the
    // parked row and hand back the *next* one, so the earlier
    // `next_row_cursor() == true` would map to a row the caller never sees.
    let mut client = create_test_client();
    client.current_metadata = Some(stale_metadata());
    client.current_result_set_has_been_read_till_end = false;
    client.active_row_read_state = ActiveRowReadState::RowPaused(RowPauseState {
        next_column_index: 1,
        metadata: Arc::new(ColMetadataToken::default()),
        nbc_null_bitmap: None,
        decryptor: None,
    });

    let mut sink = DiscardRowWriter;
    let err = client
        .next_row_into(&mut sink)
        .await
        .expect_err("push path must reject a parked pull-cursor row");
    assert!(
        matches!(err, UsageError(_)),
        "expected UsageError, got {err:?}"
    );

    // The guard must leave the parked row in place (not consume the wire),
    // so the caller can still finish it with `next_row_cursor`.
    assert!(
        matches!(
            client.active_row_read_state,
            ActiveRowReadState::RowPaused(_)
        ),
        "guard must not disturb the parked row state"
    );
}

#[tokio::test]
async fn peek_past_current_row_reports_end_of_set_and_releases_batch() {
    // Every column of the current row has already been read (the caller's
    // obligation), so `active_row_read_state` is `Idle` and the wire's next
    // token is the terminating DONE — exactly what the ODBC busy gate uses
    // to release a connection early instead of waiting for an explicit
    // cursor close (AB#47508).
    let transport = TestTransport::with_tokens(vec![done_no_more()]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.current_result_set_has_been_read_till_end = false;
    client.execution_context.set_has_open_batch(true);

    let has_more = client.peek_past_current_row().await.unwrap();

    assert!(!has_more, "no more rows: the DONE carried no MORE flag");
    assert!(client.current_result_set_has_been_read_till_end);
    assert!(!client.has_open_batch());
    assert!(
        !client.row_already_positioned,
        "nothing was parked; the flag must stay clear"
    );
}

#[tokio::test]
async fn complete_current_result_drains_rpc_tail_and_captures_prepared_handle() {
    // The second DONEINPROC is the EXEC statement of a prepared procedure call:
    // no count, so navigation would skip it and the tail reads through it. A
    // counted one (an assignment under NOCOUNT OFF) stops the read, as in
    // msodbcsql 18.07, and the next advance reaches the return tokens.
    for assignment in [false, true] {
        let mut tokens = vec![done_in_proc_more(), done_in_proc_more()];
        if assignment {
            tokens.push(done_in_proc_assignment());
        }
        tokens.extend([
            Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
            Tokens::ReturnStatus(ReturnStatusToken { value: 0 }),
            done_proc_no_more(),
        ]);
        let transport = TestTransport::with_tokens(tokens);
        let mut client = create_test_client_with_transport(transport);
        client.current_metadata = Some(stale_metadata());
        client.current_result_set_has_been_read_till_end = false;
        client.execution_context.set_has_open_batch(true);
        client.pending_capture = Some(sid(1));

        assert!(!client.peek_past_current_row().await.unwrap());
        assert!(client.has_open_batch(), "DONE_MORE keeps the RPC open");
        assert_eq!(client.complete_current_result().await.unwrap(), !assignment);
        if assignment {
            assert!(client.has_open_batch());
            assert!(matches!(client.last_return_status, ReturnStatus::NotReceived));
            assert_eq!(client.advance().await.unwrap(), StatementResult::End);
        }

        assert!(!client.has_open_batch());
        assert_eq!(client.prepared_handles.get(&sid(1)).copied(), Some(9));
        assert!(matches!(
            client.last_return_status,
            ReturnStatus::Received(0)
        ));
    }
}

#[tokio::test]
async fn complete_current_result_retires_a_truncated_rpc_tail() {
    let transport = TestTransport::with_tokens(vec![done_in_proc_more()]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.current_result_set_has_been_read_till_end = false;
    client.execution_context.set_has_open_batch(true);

    assert!(!client.peek_past_current_row().await.unwrap());
    assert!(matches!(
        client.complete_current_result().await,
        Err(crate::error::Error::ConnectionClosed(_))
    ));
    assert!(!client.has_open_batch());
    assert!(client.is_connection_dead());
    assert!(client.current_result_set_has_been_read_till_end);
}

#[tokio::test]
async fn advancing_to_a_no_row_result_clears_the_rpc_tail_gate() {
    let transport = TestTransport::with_tokens(vec![
        done_in_proc_more(),
        done_count(CurrentCommand::Update, 3, true),
    ]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.execution_context.set_has_open_batch(true);

    assert!(!client.peek_past_current_row().await.unwrap());
    assert!(!client.complete_current_result().await.unwrap());
    assert!(client.current_result_ended_with_done_in_proc);

    assert!(matches!(
        client.advance().await,
        Ok(StatementResult::NoRows {
            rows_affected: Some(3)
        })
    ));
    assert!(
        !client.current_result_ended_with_done_in_proc,
        "a plain batch DONE must not leave the previous RPC's tail gate armed"
    );
}

#[tokio::test]
async fn complete_current_result_abandons_the_batch_when_a_tail_token_fails() {
    // The tail parses far enough to park the next result, then reports the
    // failed RETURNVALUE. Leaving that batch open would strand the ODBC
    // busy claim on a statement whose cursor is already finished.
    let transport = TestTransport::with_tokens(vec![
        done_in_proc_more(),
        Tokens::ReturnValue(ae_return_value_token(
            "@out",
            ColumnValues::Bytes(vec![1, 2, 3]),
            Some(ae_crypto_metadata()),
        )),
        empty_col_metadata(),
        done_no_more(),
    ]);
    let mut client = create_test_client_with_transport(transport);
    client.current_metadata = Some(stale_metadata());
    client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;
    client.execution_context.set_has_open_batch(true);

    assert!(!client.peek_past_current_row().await.unwrap());
    assert!(matches!(
        client.complete_current_result().await,
        Err(crate::error::Error::ColumnEncryptionError(_))
    ));
    assert!(!client.has_open_batch());
    assert!(client.parked_token.is_none());
}

#[tokio::test]
async fn advance_abandons_the_batch_when_a_tail_token_fails() {
    // The other `settle_rpc_terminator` call site. Propagating the failure
    // with the batch still open would mask it behind ALREADY_EXECUTING_ERROR
    // on every later command for the whole connection.
    let transport = TestTransport::with_tokens(vec![
        info_token(0, 0, "print"),
        done_in_proc_more(),
        Tokens::ReturnValue(ae_return_value_token(
            "@out",
            ColumnValues::Bytes(vec![1, 2, 3]),
            Some(ae_crypto_metadata()),
        )),
        empty_col_metadata(),
        done_no_more(),
    ]);
    let mut client = create_test_client_with_transport(transport);
    client.current_command_ce_setting = ExecutionColumnEncryptionSetting::Enabled;
    client.current_result_set_has_been_read_till_end = true;
    client.execution_context.set_has_open_batch(true);

    assert!(matches!(
        client.advance().await,
        Err(crate::error::Error::ColumnEncryptionError(_))
    ));
    assert!(!client.command_is_busy());
    assert!(client.parked_token.is_none());
}
