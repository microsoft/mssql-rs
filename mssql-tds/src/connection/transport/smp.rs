// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Session Multiplex Protocol (`[MC-SMP]`) transport layer for MARS.

// Dark-launched for upcoming W1-1 (`smp::multiplexer`) slice (#953).
#[allow(dead_code)]
pub(crate) mod driver;
pub(crate) mod header;
// Dark-launched for upcoming W1-1 (`smp::multiplexer`) slice (#953).
#[allow(dead_code)]
pub(crate) mod io;
pub(crate) mod session;
// Dark-launched for upcoming W1-1 (`smp::multiplexer`) slice (#953).
#[allow(dead_code)]
pub(crate) mod shared;

#[allow(unused_imports)]
pub(crate) use header::{
    INITIAL_SMP_WINDOW, MAX_SMP_FRAME_LENGTH, SMP_HEADER_SIZE, SMP_ID, SmpFlags, SmpHeader,
};
#[allow(unused_imports)]
pub(crate) use session::{
    MAX_GROWN_SMP_RECV_WINDOW, MAX_LOCAL_INFLIGHT_SENDS_PER_SID, MAX_SMP_RECV_WINDOW,
    SmpRecvWindow, SmpSessionState,
};
