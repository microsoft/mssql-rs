// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Prepared execution over RPC (MS-TDS 2.2.6.6): `sp_prepexec` prepares a
//! registered query under a handle that `sp_execute` runs and `sp_unprepare`
//! frees.

use std::collections::HashMap;
use std::time::Duration;

use bytes::BytesMut;

use crate::protocol::{
    INTN, build_done_response, build_procedure_done_response, build_procedure_results,
    build_query_results,
};
use crate::query_response::{QueryRegistry, RPC_DELAY_KEY};

/// `sp_execute`'s `ProcID` (MS-TDS 2.2.6.6).
pub const SP_EXECUTE: u16 = 12;
/// `sp_prepexec`'s `ProcID`.
pub const SP_PREPEXEC: u16 = 13;
/// `sp_unprepare`'s `ProcID`.
pub const SP_UNPREPARE: u16 = 15;

/// A procedure an RPC request calls by `ProcID`, with its first parameter's
/// value when that is a non-NULL INT: the handle `sp_execute` and
/// `sp_unprepare` take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcProcCall {
    pub proc_id: u16,
    pub first_int: Option<i32>,
}

/// Reads an RPC request body (MS-TDS 2.2.6.6) as far as its first parameter:
/// `ALL_HEADERS`, `0xFFFF` and the `ProcID`, the option flags, then the
/// parameter's name, status and `INTN` value. `None` for a procedure called by
/// name.
pub fn parse_rpc_proc_call(body: &[u8]) -> Option<RpcProcCall> {
    let headers_len = usize::try_from(u32::from_le_bytes(body.get(..4)?.try_into().ok()?)).ok()?;
    let [0xFF, 0xFF, id_lo, id_hi, _, _, params @ ..] = body.get(headers_len..)? else {
        return None;
    };
    let first_int = match params {
        [name_len, rest @ ..] => match rest.get(usize::from(*name_len) * 2..) {
            Some([_status, INTN, 4, 4, value @ ..]) => {
                Some(i32::from_le_bytes(value.get(..4)?.try_into().ok()?))
            }
            _ => None,
        },
        [] => None,
    };
    Some(RpcProcCall {
        proc_id: u16::from_le_bytes([*id_lo, *id_hi]),
        first_int,
    })
}

/// The mock's answer to one RPC request.
#[derive(Debug)]
pub struct RpcAnswer {
    /// The procedure the request called by `ProcID`, if it did.
    pub call: Option<RpcProcCall>,
    /// How long to hold `response` back.
    pub delay: Option<Duration>,
    pub response: BytesMut,
}

/// The queries `sp_prepexec` prepared on one connection, by handle. SQL
/// Server's handles belong to the connection, so every MARS session can run
/// and free them.
#[derive(Debug, Default)]
pub struct PreparedPlans {
    last_handle: i32,
    queries: HashMap<i32, String>,
}

impl PreparedPlans {
    /// Answers the RPC request `body` from `registry`.
    ///
    /// `sp_prepexec` of a registered query prepares it under a new handle,
    /// which its answer returns as `@handle`; `sp_execute` runs a handle's
    /// query and `sp_unprepare` frees the handle. Any other request, including
    /// one naming a handle this connection did not prepare (such as a test's
    /// injected one), is answered by the registered query whose text it
    /// contains, or else by a lone DONE after [`RPC_DELAY_KEY`]'s delay.
    pub fn answer(&mut self, body: &[u8], registry: &QueryRegistry) -> RpcAnswer {
        let call = parse_rpc_proc_call(body);
        let unmatched_delay = registry.get(RPC_DELAY_KEY).and_then(|r| r.delay);
        let proc_id = call.map(|call| call.proc_id);
        let held = call
            .and_then(|call| call.first_int)
            .filter(|handle| self.queries.contains_key(handle));
        let query = match (proc_id, held) {
            (Some(SP_UNPREPARE), Some(handle)) => {
                self.queries.remove(&handle);
                return RpcAnswer {
                    call,
                    delay: unmatched_delay,
                    response: build_procedure_done_response(),
                };
            }
            (Some(SP_EXECUTE), Some(handle)) => Some(self.queries[&handle].clone()),
            _ => registry
                .find_by_contained_utf16_text(body)
                .map(str::to_string),
        };
        let Some((query, registered)) =
            query.and_then(|query| registry.get(&query).map(|registered| (query, registered)))
        else {
            return RpcAnswer {
                call,
                delay: unmatched_delay,
                response: build_done_response(),
            };
        };
        let data_classification = registry.data_classification(&query);
        let following = registry.following_result_sets(&query);
        let trailing_info = registry.trailing_info(&query);
        let response = match (proc_id, held) {
            (Some(SP_EXECUTE), Some(_)) => build_procedure_results(
                registered,
                data_classification,
                following,
                trailing_info,
                None,
            ),
            (Some(SP_PREPEXEC), _) if registered.terminal_error.is_none() => {
                self.last_handle += 1;
                self.queries.insert(self.last_handle, query);
                build_procedure_results(
                    registered,
                    data_classification,
                    following,
                    trailing_info,
                    Some(self.last_handle),
                )
            }
            _ => build_query_results(registered, data_classification, following, trailing_info),
        };
        RpcAnswer {
            call,
            delay: registered.delay,
            response,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PACKET_HEADER_SIZE;
    use crate::query_response::{
        ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType, TerminalError,
    };

    /// An RPC request body calling `proc_id` (MS-TDS 2.2.6.6) whose parameters
    /// are `params`, after an autocommit `ALL_HEADERS` (2.2.5.3).
    fn rpc_body(proc_id: u16, params: &[u8]) -> Vec<u8> {
        let mut body = vec![22, 0, 0, 0, 18, 0, 0, 0, 2, 0];
        body.extend_from_slice(&[0; 8]);
        body.extend_from_slice(&[1, 0, 0, 0]);
        body.extend_from_slice(&[0xFF, 0xFF]);
        body.extend_from_slice(&proc_id.to_le_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(params);
        body
    }

    /// An unnamed INT parameter `[name length, status, INTN, max length, length, value]`.
    fn int_param(value: i32) -> Vec<u8> {
        let mut param = vec![0, 0, INTN, 4, 4];
        param.extend_from_slice(&value.to_le_bytes());
        param
    }

    /// `sp_prepexec`'s NULL output `@handle`, then `sql`: the statement text is
    /// all the mock reads of the remaining parameters.
    fn prepexec_body(sql: &str) -> Vec<u8> {
        let mut params = vec![0, 0x01, INTN, 4, 0];
        params.extend(sql.encode_utf16().flat_map(u16::to_le_bytes));
        rpc_body(SP_PREPEXEC, &params)
    }

    fn rows(column: &str, value: i32) -> QueryResponse {
        QueryResponse::new(
            vec![ColumnDefinition::new(column, SqlDataType::Int)],
            vec![Row::new(vec![ColumnValue::Int(value)])],
        )
    }

    fn payload(packet: &BytesMut) -> &[u8] {
        &packet[PACKET_HEADER_SIZE..]
    }

    #[test]
    fn parse_rpc_proc_call_reads_the_procedure_and_its_int_handle() {
        assert_eq!(
            parse_rpc_proc_call(&rpc_body(SP_EXECUTE, &int_param(-7))),
            Some(RpcProcCall {
                proc_id: 12,
                first_int: Some(-7)
            })
        );
        let mut named = vec![7];
        named.extend("@handle".encode_utf16().flat_map(u16::to_le_bytes));
        named.extend_from_slice(&[0x01, INTN, 4, 4, 0x34, 0x12, 0, 0]);
        assert_eq!(
            parse_rpc_proc_call(&rpc_body(SP_UNPREPARE, &named)),
            Some(RpcProcCall {
                proc_id: 15,
                first_int: Some(0x1234)
            })
        );
        assert_eq!(
            parse_rpc_proc_call(&prepexec_body("SELECT 1")),
            Some(RpcProcCall {
                proc_id: 13,
                first_int: None
            }),
            "a NULL @handle has no value"
        );
        assert_eq!(
            parse_rpc_proc_call(&rpc_body(SP_EXECUTE, &[])),
            Some(RpcProcCall {
                proc_id: 12,
                first_int: None
            })
        );

        let mut by_name = vec![22, 0, 0, 0, 18, 0, 0, 0, 2, 0];
        by_name.extend_from_slice(&[0; 12]);
        by_name.extend_from_slice(&[2, 0, b'p', 0, b'r', 0, 0, 0]);
        assert_eq!(parse_rpc_proc_call(&by_name), None);
        let whole = rpc_body(SP_EXECUTE, &int_param(7));
        for len in [0, 3, 21, 24, 35] {
            assert_eq!(parse_rpc_proc_call(&whole[..len]), None, "cut at {len}");
        }
    }

    /// The tail of `sp_prepexec`'s answer, from the MS-TDS 2.2.7.18, 2.2.7.19
    /// and 2.2.7.8 layouts and the 4.9 example.
    #[test]
    fn a_prepexec_answer_ends_with_status_handle_and_doneproc() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        let answer = PreparedPlans::default().answer(&prepexec_body("SELECT 1"), &registry);

        let mut tail = vec![0x79, 0, 0, 0, 0, 0xAC, 0, 0, 7];
        tail.extend("@handle".encode_utf16().flat_map(u16::to_le_bytes));
        tail.extend_from_slice(&[0x01, 0, 0, 0, 0, 0x01, 0x00, 0x26, 4, 4, 1, 0, 0, 0]);
        tail.extend_from_slice(&[0xFE, 0, 0, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(
            payload(&answer.response).ends_with(&tail),
            "{:02X?}",
            answer.response
        );
        let done_in_proc = payload(&answer.response).len() - tail.len() - 13;
        assert_eq!(
            payload(&answer.response)[done_in_proc..done_in_proc + 5],
            [0xFF, 0x01, 0x00, 0xC1, 0x00],
            "the result set closes with DONEINPROC (MORE)"
        );
    }

    #[test]
    fn a_handle_runs_its_own_query_until_it_is_unprepared() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        registry.register(
            "SELECT 2",
            rows("b", 2).with_delay(Duration::from_millis(5)),
        );
        registry.register(
            RPC_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(3)),
        );
        let mut plans = PreparedPlans::default();
        let first = plans.answer(&prepexec_body("SELECT 1"), &registry);
        let second = plans.answer(&prepexec_body("SELECT 2"), &registry);
        let b = registry.get("SELECT 2").unwrap();
        assert_eq!(
            second.response,
            build_procedure_results(b, &[], &[], &[], Some(2))
        );
        assert_ne!(first.response, second.response);

        let execute = |plans: &mut PreparedPlans, handle| {
            plans.answer(&rpc_body(SP_EXECUTE, &int_param(handle)), &registry)
        };
        let ran = execute(&mut plans, 2);
        assert_eq!(
            ran.response,
            build_procedure_results(b, &[], &[], &[], None)
        );
        assert_eq!(ran.delay, Some(Duration::from_millis(5)));

        let unprepare = |plans: &mut PreparedPlans, handle| {
            plans.answer(&rpc_body(SP_UNPREPARE, &int_param(handle)), &registry)
        };
        let freed = unprepare(&mut plans, 1);
        assert_eq!(freed.response, build_procedure_done_response());
        assert_eq!(freed.delay, Some(Duration::from_secs(3)));
        let gone = execute(&mut plans, 1);
        assert_eq!(gone.response, build_done_response());
        assert_eq!(gone.delay, Some(Duration::from_secs(3)));

        // A handle this connection never issued is answered like any unmatched RPC.
        assert_eq!(unprepare(&mut plans, 9).response, build_done_response());
        assert_eq!(
            execute(&mut plans, 2).response,
            build_procedure_results(b, &[], &[], &[], None)
        );
    }

    #[test]
    fn a_failing_prepexec_issues_no_handle() {
        let mut registry = QueryRegistry::new();
        let mut failing = rows("a", 1);
        failing.terminal_error = Some(TerminalError::new(208, 16, "Invalid object name 't'."));
        registry.register("SELECT * FROM T", failing);
        registry.register("SELECT 1", rows("a", 1));
        let mut plans = PreparedPlans::default();

        let failed = plans.answer(&prepexec_body("SELECT * FROM T"), &registry);
        let failing = registry.get("SELECT * FROM T").unwrap();
        assert_eq!(failed.response, build_query_results(failing, &[], &[], &[]));
        let next = plans.answer(&prepexec_body("SELECT 1"), &registry);
        let one = registry.get("SELECT 1").unwrap();
        assert_eq!(
            next.response,
            build_procedure_results(one, &[], &[], &[], Some(1))
        );
    }
}
