// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Authentication wiring for mssql-odbc.
//!
//! [`entra`] resolves a connection's authentication method onto credentials or
//! a token factory registered in the `ClientContext`. The factories (service
//! principal, managed identity, integrated and, on Windows, interactive
//! sign-in) are shared with other consumers and live in mssql-tds behind its
//! `azure-authentication` feature, which this crate enables. This module only
//! re-exports the connect-flow entry point.

mod entra;
#[cfg(test)]
mod login_tests;

pub(crate) use entra::{UnsupportedAuth, configure_auth};
