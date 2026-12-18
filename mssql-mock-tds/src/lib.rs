// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Mock TDS Server for testing
//!
//! This crate provides a mock TDS (Tabular Data Stream) server that can be used
//! for testing SQL Server client implementations. The mock server implements a
//! subset of the TDS protocol sufficient for basic connection and query testing.
//!
//! # Example
//!
//! ```no_run
//! use mssql_mock_tds::MockTdsServer;
//!
//! #[tokio::main]
//! async fn main() {
//!     let server = MockTdsServer::new("127.0.0.1:1433").await.unwrap();
//!     server.run().await.unwrap();
//! }
//! ```

// Wired into server RPC dispatch in W0-3/W0-4 (Part of #953).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod prepared;
pub mod protocol;
pub mod query_response;
pub mod server;
// Wired into the server-side MC-SMP engine in W0-3/W0-4 (Part of #953).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod smp;
pub mod tds_tls_wrapper;
pub mod tls_helper;

pub use query_response::{
    ATTENTION_DELAY_KEY, ColumnDefinition, ColumnValue, DataClassificationAck, InfoMessage,
    LOGIN_DELAY_KEY, LeadingError, QueryRegistry, QueryResponse, RPC_DELAY_KEY, ResultSetResponse,
    Row, SqlDataType, TM_BEGIN_COMPLETION_DELAY_KEY, TM_BEGIN_DELAY_KEY, TM_COMMIT_DELAY_KEY,
    TM_COMMIT_ERROR_KEY, TM_INFO_KEY, TM_ROLLBACK_DELAY_KEY, TerminalError,
};
pub use server::{ConnectionInfo, ConnectionStore, LoginDetails, MockTdsServer, RedirectionConfig};
pub use tds_tls_wrapper::TdsTlsWrapper;
pub use tls_helper::{create_test_identity, load_identity_from_file};
