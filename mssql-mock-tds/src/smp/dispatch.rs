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
    build_update_count_response, check_request_body, frame_message, frame_packets, message_tokens,
    parse_sql_batch, parse_transaction_descriptor_header, parse_transaction_manager_flags,
    parse_transaction_manager_request, prepend_env_changes, prepend_reset_connection_ack,
};
use crate::query_response::{ATTENTION_DELAY_KEY, QueryRegistry, TerminalError};

use super::codec::{SmpConnectionDetails, SmpMockConfig, SmpTdsPacketRecord};
use super::engine::{AfterResponse, CompletedResponse, InFlight, ServerSmpSession};

fn has_all_headers(t: PacketType) -> bool {
    matches!(
        t,
        PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
    )
}

fn is_request(t: PacketType) -> bool {
    has_all_headers(t) || t == PacketType::BulkLoad
}

/// True for TDS 7.3+ (MS-TDS 2.2.3.1.3, 2.2.7.14).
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
    outbound_data_pending: bool,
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
        // MS-TDS 3.2.5.8 / 3.3.5.9: only ATTENTION may precede response end; queue other requests.
        if session.pending_batch.is_empty()
            && is_request(header.packet_type)
            && (session.request_pending() || outbound_data_pending)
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
            transaction_descriptor: if first_of_message && has_all_headers(packet_type) {
                parse_transaction_descriptor_header(&packet_data[PACKET_HEADER_SIZE..])
            } else {
                None
            },
        });

        if !first_of_message && session.pending_batch[0] != packet_type as u8 {
            // MS-TDS 2.2.1.7: incomplete requests end with EOM | IGNORE before ATTENTION.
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

        // MS-TDS 2.2.3.1.2: record Status breaches; ignore unused bits.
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
        } else if resets && !has_all_headers(packet_type) {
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
        }

        if is_request(packet_type) {
            if header.status.is_ignore() {
                session.pending_batch.clear();
                session.current_message_reset = false;
                let pkt = frame_message(
                    PacketType::TabularResult,
                    build_done_token_with_status(0x0002, 0),
                );
                session.finish_response(pkt, AfterResponse::Nothing, false, config);
                continue;
            }
            if !header.status.is_end_of_message() {
                if first_of_message {
                    session.short_packet_recorded = false;
                }
                // MS-TDS 2.2.3.1.3: TDS 7.3+ non-EOM client packets use negotiated packet size.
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
                let start = if session.pending_batch.is_empty() {
                    0
                } else {
                    PACKET_HEADER_SIZE
                };
                session
                    .pending_batch
                    .extend_from_slice(&packet_data[start..]);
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
        let reset_requested = std::mem::take(&mut session.current_message_reset);
        if reset_requested {
            details.reset_connection_count += 1;
            prepared.clear_plans();
        }
        let wants_reset_ack = reset_requested
            && !config.omit_reset_connection_ack
            && query_registry.lock().await.reset_connection_ack();

        let packet_body = &full_packet[PACKET_HEADER_SIZE..];
        let sid = session.sid;

        // MS-TDS 2.2.5.3, 2.2.6.6, 2.2.6.7, 2.2.6.9 body rules.
        if has_all_headers(packet_type) {
            let mut check =
                check_request_body(packet_type, packet_body, config.login_ack_tds_version);
            let fatal = check.rejection.is_none()
                && (packet_type == PacketType::RpcRequest || check.tm_payload_invalid);
            let last_fatal = if fatal { check.breaches.pop() } else { None };
            for breach in check.breaches {
                details
                    .protocol_violations
                    .push(format!("{packet_type:?} message on SID {sid} {breach}"));
            }
            if let Some(last) = last_fatal {
                return Err(ProtocolError::Protocol(format!(
                    "{packet_type:?} message on SID {sid} {last}"
                )));
            }
            if let Some(rejection) = check.rejection {
                // Reset precedes request processing (MS-TDS 2.2.3.1.2).
                dispatch_ok(
                    session,
                    resp_tx,
                    config,
                    None,
                    build_error_response(rejection),
                    wants_reset_ack,
                );
                continue;
            }
        }

        match header.packet_type {
            PacketType::Attention => {
                // MS-TDS 2.2.3.1.1: attention signals carry no payload.
                if !packet_body.is_empty() {
                    details.protocol_violations.push(format!(
                        "Attention packet on SID {sid} carries {} bytes of data, where an \
                         attention signal has none (MS-TDS 2.2.3.1.1)",
                        packet_body.len()
                    ));
                }
                // MS-TDS 2.2.1.7, 2.2.3.1.2, 3.2.5.9: flush owed reset ack before DONE_ATTN.
                let (owes_reset_ack, next_packet_id) = session.abort_in_flight();
                let delay = query_registry
                    .lock()
                    .await
                    .get(ATTENTION_DELAY_KEY)
                    .and_then(|r| r.delay);
                dispatch_response(
                    session,
                    resp_tx,
                    config,
                    delay,
                    build_attention_ack_packet_from(next_packet_id),
                    owes_reset_ack,
                    AfterResponse::Nothing,
                    Some(next_packet_id),
                );
            }
            PacketType::SqlBatch => {
                tx_headers.extend(parse_transaction_descriptor_header(packet_body));
                match parse_sql_batch(packet_body) {
                    Ok(sql) => {
                        let reg = query_registry.lock().await;
                        let db = reg.database_change(&sql).map(str::to_string);
                        let lang = reg.language_change(&sql).map(str::to_string);
                        let update_count = reg.update_count(&sql);
                        let fin_after = reg.fins_session_after(&sql);
                        let closes_after = reg.closes_connection_after(&sql);
                        let final_done_stall = reg.final_done_stall(&sql);
                        let lookup = reg.get(&sql).cloned().map(|r| {
                            (
                                r,
                                reg.data_classification(&sql).to_vec(),
                                reg.following_result_sets(&sql).to_vec(),
                                reg.trailing_info(&sql).to_vec(),
                            )
                        });
                        drop(reg);

                        let (delay, mut resp) = match (update_count, lookup) {
                            (Some(rows), l) => (
                                l.and_then(|(r, ..)| r.delay),
                                build_update_count_response(rows),
                            ),
                            (None, Some((r, dc, next, info))) => {
                                let pkt = build_query_results(&r, &dc, &next, &info);
                                (r.delay, pkt)
                            }
                            (None, None) => (
                                None,
                                frame_message(PacketType::TabularResult, build_done_token(0)),
                            ),
                        };
                        resp = prepend_env_changes(resp, db.as_deref(), lang.as_deref());
                        let after = if closes_after {
                            AfterResponse::CloseConnection
                        } else if fin_after {
                            AfterResponse::FinSession
                        } else {
                            AfterResponse::Nothing
                        };
                        match final_done_stall {
                            Some(stall) => dispatch_before_final_done(
                                session,
                                resp_tx,
                                delay,
                                message_tokens(&resp).expect("a framed batch response"),
                                wants_reset_ack,
                                stall,
                                after,
                            ),
                            None => dispatch_response(
                                session,
                                resp_tx,
                                config,
                                delay,
                                resp,
                                wants_reset_ack,
                                after,
                                None,
                            ),
                        }
                    }
                    Err(err) => {
                        warn!("Mock SMP failed to parse SQL batch on SID {sid}: {err}");
                        // MS-TDS 2.2.3.1.2: acknowledge reset even on batch parse error.
                        dispatch_ok(
                            session,
                            resp_tx,
                            config,
                            None,
                            build_error_response(&format!("Parse error: {err}")),
                            wants_reset_ack,
                        );
                    }
                }
            }
            PacketType::RpcRequest => {
                tx_headers.extend(parse_transaction_descriptor_header(packet_body));
                let answer = prepared.answer(packet_body, &*query_registry.lock().await)?;
                if let Some(call) = answer.call {
                    details.rpc_calls.push((sid, call));
                }
                dispatch_ok(
                    session,
                    resp_tx,
                    config,
                    answer.delay,
                    answer.response,
                    wants_reset_ack,
                );
            }
            PacketType::TransactionManager => {
                let request_type = parse_transaction_manager_request(packet_body).unwrap_or(0);
                let flags = parse_transaction_manager_flags(packet_body);
                tm_requests.push((request_type, flags));
                if requests_pending_elsewhere {
                    details.tm_requests_beside_pending.push(request_type);
                }
                // SQL Server 2025 refuses COMMIT/ROLLBACK (3981) and outer BEGIN (3988)
                // while another request is pending; MS-TDS 2.2.5.3.2 omits this.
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
                            .is_some_and(|(d, _)| d == 0) =>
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
                    Some(completion_delay) => dispatch_before_final_done(
                        session,
                        resp_tx,
                        answer.delay,
                        answer.tokens,
                        wants_reset_ack,
                        completion_delay,
                        AfterResponse::Nothing,
                    ),
                    None => dispatch_ok(
                        session,
                        resp_tx,
                        config,
                        answer.delay,
                        frame_message(PacketType::TabularResult, answer.tokens),
                        wants_reset_ack,
                    ),
                }
            }
            PacketType::BulkLoad => {
                // MS-TDS 2.2.6.8: validate COLMETADATA -> ROW* -> DONE; report validated row count.
                let rows = validate_bulk_load_stream(packet_body)?;
                let pkt = frame_message(
                    PacketType::TabularResult,
                    build_done_token_with_status(0x0010, rows),
                );
                dispatch_ok(session, resp_tx, config, None, pkt, wants_reset_ack);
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

fn dispatch_ok(
    session: &mut ServerSmpSession,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    config: &SmpMockConfig,
    delay: Option<Duration>,
    response: BytesMut,
    reset_ack: bool,
) {
    dispatch_response(
        session,
        resp_tx,
        config,
        delay,
        response,
        reset_ack,
        AfterResponse::Nothing,
        None,
    );
}

/// Sends `response` immediately or after `delay` unless canceled by ATTENTION or `FIN`.
/// `attention_next_id` continues packet numbering across repeated ATTENTIONs; `Some(1)` resumes a held empty EOM.
#[allow(clippy::too_many_arguments)]
fn dispatch_response(
    session: &mut ServerSmpSession,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    config: &SmpMockConfig,
    delay: Option<Duration>,
    response: BytesMut,
    reset_ack: bool,
    after: AfterResponse,
    attention_next_id: Option<u8>,
) {
    let continues_held_eom = attention_next_id == Some(1);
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
        attention_next_id.unwrap_or(1),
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

/// Sends response tokens before their final DONE without EOM, then sends the
/// DONE after `completion_delay`. A response that is only its final DONE sends
/// nothing early, since a client rejects a payload-free packet that does not
/// end the message: the DONE (or an ATTENTION's `DONE_ATTN`) is packet 1.
fn dispatch_before_final_done(
    session: &mut ServerSmpSession,
    resp_tx: &mpsc::UnboundedSender<CompletedResponse>,
    delay: Option<Duration>,
    tokens: BytesMut,
    reset_ack: bool,
    completion_delay: Duration,
    after: AfterResponse,
) {
    let tokens = if reset_ack {
        let mut acked = build_reset_connection_envchange_token();
        acked.extend_from_slice(&tokens);
        acked
    } else {
        tokens
    };
    let split = tokens.len() - build_done_token(0).len();
    let (begun, next_id) = if split == 0 {
        (None, 1)
    } else {
        let (begun, next_id) = frame_packets(PacketType::TabularResult, &tokens[..split], 1, false);
        (Some(begun), next_id)
    };
    let (done, _) = frame_packets(PacketType::TabularResult, &tokens[split..], next_id, true);
    let tx = resp_tx.clone();
    let sid = session.sid;
    session.in_flight = Some(InFlight::spawn(reset_ack, 1, |request| async move {
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        if let Some(begun) = begun {
            let _ = tx.send(CompletedResponse {
                sid,
                request,
                response: begun,
                after: AfterResponse::Nothing,
                partial: true,
                next_packet_id: next_id,
                continues_held_eom: false,
            });
        }
        tokio::time::sleep(completion_delay).await;
        let _ = tx.send(CompletedResponse {
            sid,
            request,
            response: done,
            after,
            partial: false,
            next_packet_id: 1,
            continues_held_eom: false,
        });
    }));
}
