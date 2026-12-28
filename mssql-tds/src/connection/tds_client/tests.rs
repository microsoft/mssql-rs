// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

// These sections share fixtures and private client state in one module.
include!("tests/core.rs");
include!("tests/statement_results.rs");
include!("tests/statement_errors.rs");
include!("tests/row_failure.rs");
include!("tests/row_decoding.rs");
include!("tests/response_state.rs");
include!("tests/reconnect.rs");
include!("tests/prepared_execution.rs");
include!("tests/result_counts.rs");
include!("tests/response_drain.rs");
include!("tests/transaction_response.rs");
include!("tests/streamed_write.rs");
include!("tests/streamed_execution.rs");

#[path = "tests/request_text.rs"]
mod request_text;
#[path = "tests/streamed_tvp.rs"]
mod streamed_tvp;
