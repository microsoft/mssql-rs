// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Multiple Active Result Sets (MARS) shared state machines, session cache,
//! and `[MC-SMP]` receive-window sizing.
//!
//! Dark-launched ahead of MARS connection wiring: keeps up to
//! [`DEFAULT_MARS_SESSION_CACHE_CAPACITY`] (10) idle logical `[MC-SMP]`
//! sessions cached for reuse on one physical transport once activated.

mod connection;
mod state;
#[cfg(test)]
mod tests;

use std::time::Duration;

use crate::connection::transport::smp::{
    INITIAL_SMP_WINDOW, MAX_GROWN_SMP_RECV_WINDOW, MAX_SMP_RECV_WINDOW, SmpRecvWindow,
};
use crate::core::Version;

#[allow(unused_imports)]
pub(crate) use connection::MarsConnection;

#[cfg(any(test, feature = "test-util"))]
#[allow(unused_imports)]
pub(crate) use state::MarsSettlementCounts;

#[allow(unused_imports)]
pub(crate) use state::{
    ActiveRequestToken, AdmittedMarsOp, CachedDescribe, ConnectionLifecycleState, EnvFields,
    Lifecycle, LifecycleGuard, MarsSessionDisposition, RequestInterval, ResetCarrierGuard,
    ResetPhase, SharedEnvState, SharedPreparedState, TransactionState,
    classify_transport_for_disposal, command_deadline, earliest_deadline,
};

/// Maximum idle logical SMP sessions cached per physical MARS connection.
///
/// Matches `Microsoft.Data.SqlClient`'s `TdsParserSessionPool.MaxInactiveCount = 10`.
pub(crate) const DEFAULT_MARS_SESSION_CACHE_CAPACITY: usize = 10;

/// Bounded settlement timeout for an autocommit dirty-drop `ATTENTION` drain.
pub(super) const DIRTY_DROP_SETTLEMENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound on a graceful `[MC-SMP]` shutdown before the physical stream is aborted.
pub(super) const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// What the environment resync asks the server. A `varchar` cast takes the
/// current database's default collation, and its column metadata carries the
/// same five bytes `ENVCHANGE` type 7 (`SqlCollation`, `MS-TDS 2.2.7.9`) reports.
pub(super) const ENV_RESYNC_QUERY: &str = "SELECT DB_NAME(), @@LANGUAGE, CAST(NULL AS varchar(1))";

/// First SQL Server major version (2017) verified to honor an `[MC-SMP]` receive
/// window wider than the four packets of `MC-SMP 3.1.3.1`, up to 1024 packets; see
/// `docs/protocols/spec-ambiguities.md` (`MC-SMP 3.1.3.1 / 3.1.5.2.3`).
const MIN_SERVER_MAJOR_FOR_WIDE_SMP_WINDOW: u8 = 14;

/// Target bytes of base in-flight SMP receive credit per logical session on
/// verified servers (yielding the 64-packet base window measured with 8,000-byte
/// packets in `docs/protocols/spec-ambiguities.md`, `MC-SMP 3.1.3.1 / 3.1.5.2.3`;
/// smaller packets clamp to [`MAX_SMP_RECV_WINDOW`], e.g. 256 KiB at 4 KiB).
const MARS_RECV_WINDOW_BYTES: u32 = 512 * 1024;

/// Ceiling on one session's grown receive window while a single stream drains it.
const MARS_MAX_RECV_WINDOW_BYTES: u32 = 8 * 1024 * 1024;

/// `[MC-SMP]` receive window bounds, in packets, of every MARS session of a
/// connection with the given negotiated packet size and LOGINACK server version.
///
/// Servers that are not verified to honor a wider window keep the spec default
/// (`MC-SMP 3.1.3.1`) and never grow.
pub(crate) fn mars_recv_window(packet_size: u32, server_version: Option<Version>) -> SmpRecvWindow {
    if !server_version.is_some_and(|v| v.major >= MIN_SERVER_MAJOR_FOR_WIDE_SMP_WINDOW) {
        return INITIAL_SMP_WINDOW.into();
    }
    let packet_size = packet_size.max(1);
    let base =
        (MARS_RECV_WINDOW_BYTES / packet_size).clamp(INITIAL_SMP_WINDOW, MAX_SMP_RECV_WINDOW);
    SmpRecvWindow {
        base,
        max: (MARS_MAX_RECV_WINDOW_BYTES / packet_size).clamp(base, MAX_GROWN_SMP_RECV_WINDOW),
    }
}
