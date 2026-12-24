// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Server-side `[MC-SMP]` engine for `mssql-mock-tds`.

mod codec;
mod dispatch;
mod engine;
#[cfg(test)]
mod tests;

pub use codec::{
    INITIAL_SMP_WINDOW, SMP_HEADER_SIZE, SMP_ID, SmpConnectionDetails, SmpFlags, SmpHeader,
    SmpMockConfig, SmpTdsPacketRecord,
};
pub use engine::run_smp_connection;
pub(crate) use engine::{SmpTelemetryPublisher, run_smp_connection_with_publisher};
