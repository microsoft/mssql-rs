// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared unit-test helpers and submodules for [`super`].

mod state_and_cache;

pub(super) use std::sync::Arc;
pub(super) use std::sync::atomic::{AtomicUsize, Ordering};
pub(super) use std::time::Duration;

pub(super) use tokio::io::duplex;
pub(super) use tokio::task::JoinSet;

pub(super) use crate::connection::client_context::ClientContext;
pub(super) use crate::connection::execution_context::ExecutionContext;
pub(super) use crate::connection::tds_client::{StatementId, TdsClient};
pub(super) use crate::connection::transport::any_transport::AnyTransport;
pub(super) use crate::connection::transport::network_transport::{
    NetworkTransport, SmpTransportTemplate,
};
pub(super) use crate::connection::transport::smp::{
    INITIAL_SMP_WINDOW, MAX_GROWN_SMP_RECV_WINDOW, MAX_SMP_RECV_WINDOW, SMP_HEADER_SIZE, SmpFlags,
    SmpHeader, SmpMultiplexer, SmpRecvWindow, SmpSession,
};
pub(super) use crate::core::{CancelHandle, EncryptionSetting, Version};
pub(super) use crate::error::{Error, TimeoutErrorType};
pub(super) use crate::handler::handler_factory::create_test_negotiated_settings_internal;
pub(super) use crate::io::reader_writer::NetworkWriter;
pub(super) use crate::message::messages::{PacketStatusFlags, PacketType, ResetConnectionMode};
pub(super) use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;
pub(super) use crate::security::query_metadata_cache::QueryMetadataCache;
pub(super) use crate::token::tokens::{EnvChangeTokenSubType, SqlCollation};

pub(super) use super::state::{
    CachedMarsSession, MarsSessionCache, bounded_wait, prepare_for_session_cache, seconds_until,
    spawn_reaping_finished,
};
pub(super) use super::*;

pub(super) fn test_template() -> SmpTransportTemplate {
    SmpTransportTemplate {
        encryption: None,
        packet_size: 4096,
        server_spid: 0,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: false,
        data_classification_version: None,
    }
}

pub(super) fn growing_mux(max: u32) -> (Arc<SmpMultiplexer>, tokio::io::DuplexStream) {
    let (client_stream, server) = duplex(8 * 1024 * 1024);
    let window = SmpRecvWindow { base: 64, max };
    let mux = SmpMultiplexer::start(Box::new(client_stream), window);
    (mux, server)
}

pub(super) fn build_smp_client(session: SmpSession) -> Box<TdsClient> {
    let net = NetworkTransport::from_smp_session(session, &test_template());
    Box::new(TdsClient::new(
        AnyTransport::network(net),
        create_test_negotiated_settings_internal(),
        ExecutionContext::new(),
        ClientContext::with_data_source("tcp:localhost,1433"),
        Vec::new(),
    ))
}

/// The peer sends `count` packets of 8,000 bytes on `session` from `first_seq`,
/// and the session's reader retrieves them at one instant: a fast reader.
pub(super) async fn retrieve_fast(
    server: &mut tokio::io::DuplexStream,
    session: &SmpSession,
    first_seq: u32,
    count: u32,
) {
    use tokio::io::AsyncWriteExt;

    let payload = [0u8; 8000];
    for seq in first_seq..first_seq + count {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(session.sid(), payload.len(), seq, 4)
            .unwrap()
            .encode(&mut raw);
        server.write_all(&raw).await.unwrap();
        server.write_all(&payload).await.unwrap();
    }
    for _ in 0..count {
        session.recv_data().await.unwrap().unwrap();
    }
}

/// The next frame from the client that is not a `SYN` or an `ACK`.
pub(super) async fn next_fin_or_data(server: &mut tokio::io::DuplexStream) -> SmpHeader {
    use tokio::io::AsyncReadExt;

    loop {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
            .await
            .expect("a frame in time")
            .unwrap();
        let hdr = SmpHeader::decode(&raw).unwrap();
        let mut payload = vec![0; hdr.payload_len()];
        server.read_exact(&mut payload).await.unwrap();
        if matches!(hdr.flags, SmpFlags::Fin | SmpFlags::Data) {
            return hdr;
        }
    }
}

pub(super) fn cached_sid(cached: &CachedMarsSession) -> (u16, u32) {
    let net = match cached {
        CachedMarsSession::Client(client) => client.transport.as_network().expect("SMP network"),
        CachedMarsSession::Transport(net) => net,
    };
    let session = net.smp_session_for_test();
    (session.sid(), session.granted_growth())
}
