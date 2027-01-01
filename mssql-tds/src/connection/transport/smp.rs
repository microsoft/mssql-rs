// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Session Multiplex Protocol (`[MC-SMP]`) transport layer for MARS.

pub(crate) mod driver;
pub(crate) mod header;
pub(crate) mod io;
// Dark-launched for upcoming W1-3 (`MarsConnection` / `SmpMultiplexer` integration) slice (#953).
#[allow(dead_code)]
pub(crate) mod multiplexer;
pub(crate) mod session;
pub(crate) mod shared;

#[cfg(test)]
pub(crate) use driver::set_before_driver_cell_lock;
#[allow(unused_imports)]
pub(crate) use header::{
    INITIAL_SMP_WINDOW, MAX_SMP_FRAME_LENGTH, SMP_HEADER_SIZE, SMP_ID, SmpFlags, SmpHeader,
};
#[allow(unused_imports)]
pub(crate) use io::DeferredFailureHook;
#[cfg(test)]
pub(crate) use io::{
    set_after_io_guard_unlock, set_before_probe_rx_unlock_for_test,
    set_before_write_inline_core_lock, set_inside_publish_terminal_hook,
};
#[allow(unused_imports)]
pub(crate) use multiplexer::{ReuseProbe, SendOptions, SmpMultiplexer, SmpSession};
#[allow(unused_imports)]
pub(crate) use session::{
    MAX_GROWN_SMP_RECV_WINDOW, MAX_LOCAL_INFLIGHT_SENDS_PER_SID, MAX_SMP_RECV_WINDOW,
    SmpRecvWindow, SmpSessionState,
};
