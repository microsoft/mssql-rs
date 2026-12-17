// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

pub(crate) mod any_transport;
/// EXPERIMENT (A0): post-login blocking TCP I/O.
pub(crate) mod blocking_tcp;
pub(crate) mod buffers;
pub(crate) mod certificate_validator;
pub(crate) mod colmetadata_cache;
pub(crate) mod extractable_stream;
#[cfg(windows)]
pub(crate) mod localdb;
#[cfg(windows)]
pub(crate) mod named_pipes;
/// Network transport creation and TLS negotiation.
pub mod network_transport;
/// Parallel TCP connect for MultiSubnetFailover.
pub mod parallel_connect;
pub(crate) mod read_ahead;
/// Session Multiplex Protocol (`[MC-SMP]`) framing and session multiplexing for MARS.
#[allow(dead_code)]
pub(crate) mod smp;
/// SSL/TLS stream handling.
pub mod ssl_handler;
/// High-level TDS transport abstraction.
pub mod tds_transport;
/// TLS engine abstraction (native-tls, or Schannel-direct on Windows).
pub(crate) mod tls;
/// Direct Schannel TLS implementation (Windows-only), the default Windows TLS
/// engine.
#[cfg(windows)]
pub(crate) mod win_tls;
