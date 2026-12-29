// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use self::core::*;
use super::*;
use crate::connection::cursor_ops::CursorClient;
use crate::core::{CancelHandle, TdsResult};
use crate::error::Error;
use crate::io::packet_reader::TdsPacketReader;
use crate::io::token_stream::{
    ColumnPolicy, ParserContext, RowHeader, RowPauseState, RowReadResult, TdsTokenStreamReader,
};
use crate::message::parameters::rpc_parameters::StreamedSqlType;
use crate::test_client_support::byte_stream::tds_client_over_raw_bytes as client_over_bytes;
use crate::test_client_support::byte_stream::tds_client_over_raw_bytes_with_column_encryption as client_over_bytes_with_ae;
use crate::test_packet_support::{
    TestPacketBuilder, create_network_transport_with_data, create_network_transport_with_live_peer,
    create_network_transport_with_live_peer_capturing_writes,
};
use crate::token::tokens::{
    ColMetadataToken, CurrentCommand, DoneStatus, DoneToken, InfoToken, ReturnStatusToken,
    TokenType, Tokens,
};
use async_trait::async_trait;
use prepared_execution::*;
use reconnect::sid;
use response_state::{IntRow, ae_crypto_metadata, ae_return_value_token, insert_test_cek};
use result_counts::*;
use row_failure::{execute_continue, tail_done_bytes};
use statement_errors::*;
use std::collections::VecDeque;
use streamed_execution::{
    LONG_ERROR_MESSAGE_UNITS, SQL_SERVER_MESSAGE_UNITS, error_token_with_message_units,
    error_token_with_severity, utf16le,
};
use transaction_response::transaction_client_over_live_peer;

#[path = "tests/core.rs"]
mod core;
#[path = "tests/prepared_execution.rs"]
mod prepared_execution;
#[path = "tests/reconnect.rs"]
mod reconnect;
#[path = "tests/request_text.rs"]
mod request_text;
#[path = "tests/response_drain.rs"]
mod response_drain;
#[path = "tests/response_state.rs"]
mod response_state;
#[path = "tests/result_counts.rs"]
mod result_counts;
#[path = "tests/row_decoding.rs"]
mod row_decoding;
#[path = "tests/row_failure.rs"]
mod row_failure;
#[path = "tests/statement_errors.rs"]
mod statement_errors;
#[path = "tests/statement_results.rs"]
mod statement_results;
#[path = "tests/streamed_execution.rs"]
mod streamed_execution;
#[path = "tests/streamed_tvp.rs"]
mod streamed_tvp;
#[path = "tests/streamed_write.rs"]
mod streamed_write;
#[path = "tests/transaction_response.rs"]
mod transaction_response;
