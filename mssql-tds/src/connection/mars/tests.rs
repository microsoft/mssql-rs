// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared unit-test helpers and submodules for [`super`].

mod lifecycle_and_settlement;
mod state_and_cache;

pub(super) use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
pub(super) use std::sync::{Arc, Weak};
pub(super) use std::time::Duration;

pub(super) use tokio::io::duplex;
pub(super) use tokio::task::JoinSet;

pub(super) use crate::connection::client_context::ClientContext;
pub(super) use crate::connection::execution_context::ExecutionContext;
pub(super) use crate::connection::session_recovery::RecoveryContext;
pub(super) use crate::connection::tds_client::{StatementId, TdsClient};
pub(super) use crate::connection::transport::any_transport::AnyTransport;
pub(super) use crate::connection::transport::network_transport::{
    NetworkTransport, SmpSettlement, SmpTransportTemplate,
};
pub(super) use crate::connection::transport::smp::{
    INITIAL_SMP_WINDOW, MAX_GROWN_SMP_RECV_WINDOW, MAX_SMP_RECV_WINDOW, SMP_HEADER_SIZE, SmpFlags,
    SmpHeader, SmpMultiplexer, SmpRecvWindow, SmpSession,
};
pub(super) use crate::core::{CancelHandle, EncryptionSetting, TdsResult, Version};
pub(super) use crate::error::{Error, TimeoutErrorType};
pub(super) use crate::handler::handler_factory::create_test_negotiated_settings_internal;
pub(super) use crate::io::reader_writer::NetworkWriter;
pub(super) use crate::message::messages::{PacketStatusFlags, PacketType, ResetConnectionMode};
pub(super) use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;
pub(super) use crate::security::query_metadata_cache::QueryMetadataCache;
pub(super) use crate::token::tokens::{EnvChangeTokenSubType, SqlCollation};

pub(super) use super::state::{
    CachedMarsSession, MarsSessionCache, bounded_wait, seconds_until, settle_carrier_guard,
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

/// A live MARS connection eligible for idle recovery, and the peer end of its
/// transport, which must stay open for the connection to stay live.
pub(super) fn recoverable_mars() -> (Arc<MarsConnection>, tokio::io::DuplexStream) {
    let (client_stream, server_stream) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let mut rec = RecoveryContext::new();
    rec.session_recovery_negotiated = true;
    rec.client_context = Some(Box::new(ClientContext {
        connect_retry_count: 1,
        ..Default::default()
    }));
    let mars = MarsConnection::new(
        mux,
        test_template(),
        &create_test_negotiated_settings_internal(),
        rec,
    );
    (mars, server_stream)
}

/// A MARS connection over a duplex peer whose sessions advertise 64 packets
/// of receive credit and grow up to `max`.
pub(super) fn growing_mars(
    max: u32,
) -> (
    Arc<SmpMultiplexer>,
    Arc<MarsConnection>,
    tokio::io::DuplexStream,
) {
    let (client_stream, server) = duplex(8 * 1024 * 1024);
    let window = SmpRecvWindow { base: 64, max };
    let mux = SmpMultiplexer::start(Box::new(client_stream), window);
    let ns = create_test_negotiated_settings_internal();
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &ns,
        RecoveryContext::new(),
    );
    (mux, mars, server)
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

/// Waits for a multiplexer's driver task to end, having published its failure.
pub(super) async fn driver_ended(mux: &SmpMultiplexer) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while mux.read_cell().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the driver task ends");
    assert!(mux.is_dead());
}

pub(super) fn cached_net_sid(net: &NetworkTransport) -> (u16, u32) {
    let session = net.smp_session_for_test();
    (session.sid(), session.granted_growth())
}

pub(super) fn tds_tabular_packet(tokens: &[u8]) -> Vec<u8> {
    let len = (8 + tokens.len()) as u16;
    let mut pkt = Vec::with_capacity(len as usize);
    pkt.push(PacketType::TabularResult as u8);
    pkt.push(PacketStatusFlags::Eom as u8);
    pkt.extend_from_slice(&len.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.push(1);
    pkt.push(0);
    pkt.extend_from_slice(tokens);
    pkt
}

pub(super) fn tds_done_token(status: u16, row_count: u64) -> [u8; 13] {
    let mut out = [0u8; 13];
    out[0] = 0xFD;
    out[1..3].copy_from_slice(&status.to_le_bytes());
    out[5..13].copy_from_slice(&row_count.to_le_bytes());
    out
}

/// `MS-TDS 2.2.7.9` `ENVCHANGE` type 18 (`ResetConnection`): zero-length new/old values.
pub(super) fn tds_envchange_reset() -> [u8; 6] {
    [0xE3, 0x03, 0x00, 0x12, 0x00, 0x00]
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
