// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Per-session TDS request parsing, rule validation, and response dispatch over `[MC-SMP]`.

use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use tokio::sync::{Mutex, mpsc};
use tracing::warn;

use crate::prepared::{PreparedPlans, validate_bulk_load_stream};
use crate::protocol::{
    MAX_PACKET_SIZE, PACKET_HEADER_SIZE, PacketHeader, PacketType, ProtocolError, TM_BEGIN_XACT,
    TM_COMMIT_XACT, TM_ROLLBACK_XACT, answer_transaction_manager_request,
    build_attention_ack_packet_from, build_done_token, build_done_token_with_status,
    build_error_response, build_query_results, build_reset_connection_envchange_token,
    build_update_count_response, check_request_body, frame_message, frame_packets, parse_sql_batch,
    parse_transaction_descriptor_header, parse_transaction_manager_flags,
    parse_transaction_manager_request, prepend_env_changes, prepend_reset_connection_ack,
};
use crate::query_response::{ATTENTION_DELAY_KEY, QueryRegistry, TerminalError};

use super::codec::{SmpConnectionDetails, SmpMockConfig, SmpTdsPacketRecord};
use super::engine::{AfterResponse, CompletedResponse, InFlight, ServerSmpSession};

/// Whether the TDS version a LOGINACK names requires a client packet that does
/// not end its request to have the negotiated size: from TDS 7.3 on (MS-TDS
/// 2.2.3.1.3). LOGINACK names TDS 7.0 to 7.2 with a leading byte of 0x07, 0x71
/// or 0x72 (MS-TDS 2.2.7.14).
pub(super) fn requires_full_packets(login_ack_tds_version: u32) -> bool {
    !matches!(login_ack_tds_version >> 24, 0x07 | 0x71 | 0x72)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn process_session_tds_packets(
    session: &mut ServerSmpSession,
    query_registry: &Arc<Mutex<QueryRegistry>>,
    config: &SmpMockConfig,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    details: &mut SmpConnectionDetails,
    tx_headers: &mut Vec<(u64, u32)>,
    tm_requests: &mut Vec<(u16, Option<u8>)>,
    prepared: &mut PreparedPlans,
    requests_pending_elsewhere: bool,
) -> Result<(), ProtocolError> {
    while session.tds_buffer.len() >= PACKET_HEADER_SIZE {
        let header = match PacketHeader::parse(&mut &session.tds_buffer[..]) {
            Ok(h) => h,
            Err(err) => {
                return Err(ProtocolError::Protocol(format!(
                    "Unsupported TDS packet on SID {}: {err}",
                    session.sid
                )));
            }
        };
        let length = usize::from(header.length);
        if session.tds_buffer.len() < length {
            break;
        }
        // Until a response ends, only an ATTENTION may follow its request
        // (MS-TDS 3.2.5.8). A server queues a request sent sooner and runs it
        // once that response is complete (MS-TDS 3.3.5.9), so the request
        // stays in `tds_buffer` until then, and so does what follows it.
        if session.pending_batch.is_empty()
            && matches!(
                header.packet_type,
                PacketType::SqlBatch
                    | PacketType::RpcRequest
                    | PacketType::BulkLoad
                    | PacketType::TransactionManager
            )
            && session.request_pending()
        {
            if !session.request_queued {
                session.request_queued = true;
                details.protocol_violations.push(format!(
                    "{:?} on SID {} before the response to its previous request ended \
                     (MS-TDS 3.2.5.8); queued (MS-TDS 3.3.5.9)",
                    header.packet_type, session.sid
                ));
            }
            break;
        }
        session.request_queued = false;
        let packet_data = session.tds_buffer.split_to(length);
        let packet_type = header.packet_type;
        let first_of_message = session.pending_batch.is_empty();
        details.tds_packets.push(SmpTdsPacketRecord {
            sid: session.sid,
            packet_type: packet_type as u8,
            status: header.status.bits(),
            length: header.length,
            transaction_descriptor: if first_of_message
                && matches!(
                    packet_type,
                    PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
                ) {
                parse_transaction_descriptor_header(&packet_data[PACKET_HEADER_SIZE..])
            } else {
                None
            },
        });

        if !first_of_message && session.pending_batch[0] != packet_type as u8 {
            // MS-TDS 2.2.1.7: a request that is not completely sent must be ended
            // with EOM | IGNORE; an attention may only follow a complete request.
            let message = if packet_type == PacketType::Attention {
                format!(
                    "ATTENTION on SID {} in the middle of a request message (MS-TDS 2.2.1.7)",
                    session.sid
                )
            } else {
                format!(
                    "{packet_type:?} packet on SID {} in the middle of a 0x{:02x} message",
                    session.sid, session.pending_batch[0]
                )
            };
            return Err(ProtocolError::Protocol(message));
        }

        // MS-TDS 2.2.3.1.2 constrains the Status a client sends. SQL Server's
        // reaction to a breach is unverified, so the mock records it and answers
        // as before; the unused bits it ignores, as the section requires.
        let status = header.status;
        let resets = status.is_reset_connection() || status.is_reset_connection_skip_tran();
        let mut breaches = Vec::new();
        if status.is_ignore() && !status.is_end_of_message() {
            breaches.push("sets IGNORE without EOM");
        }
        if status.is_reset_connection() && status.is_reset_connection_skip_tran() {
            breaches.push("sets both RESETCONNECTION and RESETCONNECTIONSKIPTRAN");
        }
        if resets && !first_of_message {
            breaches.push("sets a reset bit but does not start its message");
        } else if resets
            && !matches!(
                packet_type,
                PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
            )
        {
            breaches.push(
                "sets a reset bit, which only a batch, RPC or transaction manager request carries",
            );
        }
        for breach in breaches {
            details.protocol_violations.push(format!(
                "{packet_type:?} packet on SID {} {breach} (MS-TDS 2.2.3.1.2)",
                session.sid
            ));
        }

        if first_of_message && resets {
            session.current_message_reset = true;
            details.reset_connection_count += 1;
        }

        if matches!(
            packet_type,
            PacketType::SqlBatch
                | PacketType::RpcRequest
                | PacketType::BulkLoad
                | PacketType::TransactionManager
        ) {
            if header.status.is_ignore() {
                session.pending_batch.clear();
                session.current_message_reset = false;
                let done = build_done_token_with_status(0x0002, 0);
                let total = (PACKET_HEADER_SIZE + done.len()) as u16;
                let mut pkt = BytesMut::with_capacity(total as usize);
                PacketHeader::new(PacketType::TabularResult, total, 1).write(&mut pkt);
                pkt.extend_from_slice(&done);
                session.finish_response(pkt, AfterResponse::Nothing, false, config);
                continue;
            }
            if !header.status.is_end_of_message() {
                if first_of_message {
                    session.short_packet_recorded = false;
                }
                // From TDS 7.3 on, a client packet that does not end its
                // request has the negotiated packet size (MS-TDS 2.2.3.1.3).
                // SQL Server's reaction is unverified, so the mock reassembles
                // the request as before and only records the violation.
                if length != MAX_PACKET_SIZE
                    && !session.short_packet_recorded
                    && requires_full_packets(config.login_ack_tds_version)
                {
                    session.short_packet_recorded = true;
                    details.protocol_violations.push(format!(
                        "{packet_type:?} packet of {length} bytes on SID {} does not end its \
                         message but is shorter than the {MAX_PACKET_SIZE}-byte packet size \
                         (MS-TDS 2.2.3.1.3)",
                        session.sid
                    ));
                }
                if session.pending_batch.is_empty() {
                    session.pending_batch.extend_from_slice(&packet_data);
                } else {
                    session
                        .pending_batch
                        .extend_from_slice(&packet_data[PACKET_HEADER_SIZE..]);
                }
                continue;
            }
        }

        let full_packet = if !session.pending_batch.is_empty() {
            let mut merged = std::mem::take(&mut session.pending_batch);
            merged.extend_from_slice(&packet_data[PACKET_HEADER_SIZE..]);
            merged
        } else {
            packet_data
        };
        let wants_reset_ack = std::mem::take(&mut session.current_message_reset)
            && !config.omit_reset_connection_ack
            && query_registry.lock().await.reset_connection_ack();

        let packet_body = &full_packet[PACKET_HEADER_SIZE..];
        let sid = session.sid;

        // MS-TDS constrains the body of a batch, RPC or transaction manager
        // request (2.2.5.3, 2.2.6.7, 2.2.6.9). Where a rule names the server's
        // reaction, the mock follows it: a request it must reject gets an error,
        // and the server stays logged in (3.3.5.9). For RPC requests without an
        // explicit error rejection, malformed ALL_HEADERS propagate as a
        // protocol error and close the connection alongside malformed targets
        // and parameters (`PreparedPlans::answer`, MS-TDS 2.2.6.6).
        if matches!(
            packet_type,
            PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
        ) {
            let mut check =
                check_request_body(packet_type, packet_body, config.login_ack_tds_version);
            if let Some(rejection) = check.rejection {
                for breach in check.breaches {
                    details
                        .protocol_violations
                        .push(format!("{packet_type:?} message on SID {sid} {breach}"));
                }
                // The reset comes before the request is processed (MS-TDS 2.2.3.1.2).
                dispatch_response(
                    session,
                    resp_tx,
                    config,
                    None,
                    build_error_response(rejection),
                    wants_reset_ack,
                    AfterResponse::Nothing,
                );
                continue;
            }
            if packet_type == PacketType::RpcRequest
                && let Some(last) = check.breaches.pop()
            {
                for breach in check.breaches {
                    details
                        .protocol_violations
                        .push(format!("{packet_type:?} message on SID {sid} {breach}"));
                }
                // Return the final breach as the protocol error so
                // `run_smp_connection` records it once without duplicating
                // earlier breaches and closes the connection.
                return Err(ProtocolError::Protocol(format!(
                    "{packet_type:?} message on SID {sid} {last}"
                )));
            }
            for breach in check.breaches {
                details
                    .protocol_violations
                    .push(format!("{packet_type:?} message on SID {sid} {breach}"));
            }
        }

        match header.packet_type {
            PacketType::Attention => {
                // An attention signal carries no data (MS-TDS 2.2.3.1.1). SQL
                // Server's reaction to one that does is unverified, so the mock
                // records it and acknowledges the attention as before.
                if !packet_body.is_empty() {
                    details.protocol_violations.push(format!(
                        "Attention packet on SID {sid} carries {} bytes of data, where an \
                         attention signal has none (MS-TDS 2.2.3.1.1)",
                        packet_body.len()
                    ));
                }
                // SQL Server sends the reset acknowledgment of a request it
                // cancels ahead of the DONE_ATTN, however soon the ATTENTION
                // follows (MS-TDS 2.2.1.7, 2.2.3.1.2, 3.2.5.9).
                let (owes_reset_ack, next_packet_id) = session.abort_in_flight();
                let delay = query_registry
                    .lock()
                    .await
                    .get(ATTENTION_DELAY_KEY)
                    .and_then(|r| r.delay);
                dispatch_response_with_continuation(
                    session,
                    resp_tx,
                    config,
                    delay,
                    build_attention_ack_packet_from(next_packet_id),
                    owes_reset_ack,
                    AfterResponse::Nothing,
                    next_packet_id,
                    next_packet_id == 1,
                );
            }
            PacketType::SqlBatch => {
                if let Some(h) = parse_transaction_descriptor_header(packet_body) {
                    tx_headers.push(h);
                }
                match parse_sql_batch(packet_body) {
                    Ok(sql) => {
                        let reg = query_registry.lock().await;
                        let database_change = reg.database_change(&sql).map(str::to_string);
                        let language_change = reg.language_change(&sql).map(str::to_string);
                        let update_count = reg.update_count(&sql);
                        let fin_after = reg.fins_session_after(&sql);
                        let closes_after = reg.closes_connection_after(&sql);
                        let lookup = reg.get(&sql).cloned().map(|r| {
                            (
                                r,
                                reg.data_classification(&sql).to_vec(),
                                reg.following_result_sets(&sql).to_vec(),
                                reg.trailing_info(&sql).to_vec(),
                            )
                        });
                        drop(reg);

                        // An update count replaces only the result sets: the
                        // registered delay and close policy still apply.
                        let (delay, mut resp) = match (update_count, lookup) {
                            (Some(rows), lookup) => (
                                lookup.and_then(|(response, ..)| response.delay),
                                build_update_count_response(rows),
                            ),
                            (
                                None,
                                Some((
                                    response_data,
                                    data_classification,
                                    following_result_sets,
                                    trailing_info,
                                )),
                            ) => {
                                let pkt = build_query_results(
                                    &response_data,
                                    &data_classification,
                                    &following_result_sets,
                                    &trailing_info,
                                );
                                (response_data.delay, pkt)
                            }
                            (None, None) => {
                                let done = build_done_token(0);
                                let total = (PACKET_HEADER_SIZE + done.len()) as u16;
                                let mut pkt = BytesMut::with_capacity(total as usize);
                                PacketHeader::new(PacketType::TabularResult, total, 1)
                                    .write(&mut pkt);
                                pkt.extend_from_slice(&done);
                                (None, pkt)
                            }
                        };
                        resp = prepend_env_changes(
                            resp,
                            database_change.as_deref(),
                            language_change.as_deref(),
                        );
                        let after = if closes_after {
                            AfterResponse::CloseConnection
                        } else if fin_after {
                            AfterResponse::FinSession
                        } else {
                            AfterResponse::Nothing
                        };
                        dispatch_response(
                            session,
                            resp_tx,
                            config,
                            delay,
                            resp,
                            wants_reset_ack,
                            after,
                        );
                    }
                    Err(err) => {
                        warn!("Mock SMP failed to parse SQL batch on SID {sid}: {err}");
                        // The reset comes before the batch is processed (MS-TDS
                        // 2.2.3.1.2), so a batch that fails to parse acknowledges it too.
                        dispatch_response(
                            session,
                            resp_tx,
                            config,
                            None,
                            build_error_response(&format!("Parse error: {err}")),
                            wants_reset_ack,
                            AfterResponse::Nothing,
                        );
                    }
                }
            }
            PacketType::RpcRequest => {
                if let Some(h) = parse_transaction_descriptor_header(packet_body) {
                    tx_headers.push(h);
                }
                let answer = prepared.answer(packet_body, &*query_registry.lock().await)?;
                if let Some(call) = answer.call {
                    details.rpc_calls.push((sid, call));
                }
                dispatch_response(
                    session,
                    resp_tx,
                    config,
                    answer.delay,
                    answer.response,
                    wants_reset_ack,
                    AfterResponse::Nothing,
                );
            }
            PacketType::TransactionManager => {
                let request_type = parse_transaction_manager_request(packet_body).unwrap_or(0);
                let flags = parse_transaction_manager_flags(packet_body);
                tm_requests.push((request_type, flags));
                if requests_pending_elsewhere {
                    details.tm_requests_beside_pending.push(request_type);
                }
                // While another request of the connection is pending, SQL Server
                // 2025 refuses COMMIT and ROLLBACK with 3981, and a BEGIN outside a
                // transaction with 3988, beginning nothing; the MARS transaction
                // descriptor rules (MS-TDS 2.2.5.3.2) do not say.
                let refusal = match request_type {
                    _ if !requests_pending_elsewhere => None,
                    TM_COMMIT_XACT | TM_ROLLBACK_XACT => Some(TerminalError::new(
                        3981,
                        16,
                        "The transaction operation cannot be performed because there are \
                         pending requests working on this transaction.",
                    )),
                    TM_BEGIN_XACT
                        if parse_transaction_descriptor_header(packet_body)
                            .is_some_and(|(descriptor, _)| descriptor == 0) =>
                    {
                        Some(TerminalError::new(
                            3988,
                            16,
                            "New transaction is not allowed because there are other threads \
                             running in the session.",
                        ))
                    }
                    _ => None,
                };
                let answer = answer_transaction_manager_request(
                    &*query_registry.lock().await,
                    request_type,
                    flags,
                    refusal.as_ref(),
                );
                match answer.completion_delay {
                    Some(completion_delay) => dispatch_begun_then_done(
                        session,
                        resp_tx,
                        answer.delay,
                        answer.tokens,
                        wants_reset_ack,
                        completion_delay,
                    ),
                    None => dispatch_response(
                        session,
                        resp_tx,
                        config,
                        answer.delay,
                        frame_message(PacketType::TabularResult, answer.tokens),
                        wants_reset_ack,
                        AfterResponse::Nothing,
                    ),
                }
            }
            PacketType::BulkLoad => {
                // Validate the MS-TDS 2.2.6.8 COLMETADATA -> ROW* -> DONE token
                // stream before acknowledging; rows are not stored, and the
                // final DONE reports the validated row count.
                let rows = validate_bulk_load_stream(packet_body)?;
                let done = build_done_token_with_status(0x0010, rows);
                let total = (PACKET_HEADER_SIZE + done.len()) as u16;
                let mut pkt = BytesMut::with_capacity(total as usize);
                PacketHeader::new(PacketType::TabularResult, total, 1).write(&mut pkt);
                pkt.extend_from_slice(&done);
                dispatch_response(
                    session,
                    resp_tx,
                    config,
                    None,
                    pkt,
                    wants_reset_ack,
                    AfterResponse::Nothing,
                );
            }
            other => {
                return Err(ProtocolError::Protocol(format!(
                    "Unexpected {other:?} packet on SMP SID {sid} after login"
                )));
            }
        }
        if session.closes_connection {
            break;
        }
    }
    Ok(())
}

/// Sends `response` now, or once `delay` passes unless an ATTENTION or `FIN`
/// ends its request first. With `reset_ack`, the response leads with the
/// reset acknowledgment, which a delayed request owes until it is sent.
fn dispatch_response(
    session: &mut ServerSmpSession,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    config: &SmpMockConfig,
    delay: Option<Duration>,
    response: BytesMut,
    reset_ack: bool,
    after: AfterResponse,
) {
    dispatch_response_with_continuation(
        session, resp_tx, config, delay, response, reset_ack, after, 1, false,
    );
}

#[allow(clippy::too_many_arguments)]
fn dispatch_response_with_continuation(
    session: &mut ServerSmpSession,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    config: &SmpMockConfig,
    delay: Option<Duration>,
    response: BytesMut,
    reset_ack: bool,
    after: AfterResponse,
    initial_next_packet_id: u8,
    continues_held_eom: bool,
) {
    let response = if reset_ack {
        prepend_reset_connection_ack(response)
    } else {
        response
    };
    let Some(delay) = delay else {
        session.finish_response(response, after, continues_held_eom, config);
        return;
    };
    let tx = resp_tx.clone();
    let sid = session.sid;
    session.in_flight = Some(InFlight::spawn(
        reset_ack,
        initial_next_packet_id,
        |request| async move {
            tokio::time::sleep(delay).await;
            let _ = tx.send(CompletedResponse {
                sid,
                request,
                response,
                after,
                partial: false,
                next_packet_id: 1,
                continues_held_eom,
            });
        },
    ));
}

/// Sends a BEGIN response's `tokens` (after `delay`) in two parts, as
/// [`TM_BEGIN_COMPLETION_DELAY_KEY`](crate::query_response::TM_BEGIN_COMPLETION_DELAY_KEY)
/// asks: everything before its final DONE in packets without EOM, then the DONE
/// once `completion_delay` passes. The request stays in flight in between, so an
/// ATTENTION then cancels only the DONE: the transaction has begun. With
/// `reset_ack`, the first part leads with the reset acknowledgment, which the
/// request owes until that part is sent.
fn dispatch_begun_then_done(
    session: &mut ServerSmpSession,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    delay: Option<Duration>,
    tokens: BytesMut,
    reset_ack: bool,
    completion_delay: Duration,
) {
    let tokens = if reset_ack {
        let mut acked = build_reset_connection_envchange_token();
        acked.extend_from_slice(&tokens);
        acked
    } else {
        tokens
    };
    let split = tokens.len() - build_done_token(0).len();
    let (begun, next_id) = frame_packets(PacketType::TabularResult, &tokens[..split], 1, false);
    let (done, _) = frame_packets(PacketType::TabularResult, &tokens[split..], next_id, true);
    let tx = resp_tx.clone();
    let sid = session.sid;
    session.in_flight = Some(InFlight::spawn(reset_ack, 1, |request| async move {
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let _ = tx.send(CompletedResponse {
            sid,
            request,
            response: begun,
            after: AfterResponse::Nothing,
            partial: true,
            next_packet_id: next_id,
            continues_held_eom: false,
        });
        tokio::time::sleep(completion_delay).await;
        let _ = tx.send(CompletedResponse {
            sid,
            request,
            response: done,
            after: AfterResponse::Nothing,
            partial: false,
            next_packet_id: 1,
            continues_held_eom: false,
        });
    }));
}
