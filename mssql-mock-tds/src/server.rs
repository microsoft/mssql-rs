// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Mock TDS Server implementation

use crate::prepared::{PreparedPlans, RpcProcCall};
use crate::protocol::{
    FEATURE_EXT_DATA_CLASSIFICATION, FEATURE_EXT_ENHANCED_ROUTING, FEATURE_EXT_JSON,
    FEATURE_EXT_SESSION_RECOVERY, PACKET_HEADER_SIZE, PacketHeader, PacketType, ProtocolError,
    TransactionNames, answer_transaction_manager_request, build_attention_ack_packet,
    build_attention_ack_packet_from, build_done_token, build_error_response, build_feature_ext_ack,
    build_feature_ext_ack_fedauth, build_fedauth_challenge_response, build_login_ack,
    build_login_ack_with_version_and_collation, build_prelogin_response,
    build_prelogin_response_full, build_query_results, build_reset_connection_envchange_token,
    build_routing_login_response, build_transaction_manager_response, build_update_count_response,
    check_request_body, debug_assert_packets_fit, frame_message, frame_packets,
    parse_fedauth_token, parse_login7, parse_login7_auth, parse_prelogin_mars_requested,
    parse_sql_batch, parse_transaction_descriptor_header, parse_transaction_manager_flags,
    parse_transaction_manager_request, prepend_env_changes, prepend_reset_connection_ack,
    read_login7_string,
};
use crate::query_response::{
    ATTENTION_DELAY_KEY, DataClassificationAck, LOGIN_DELAY_KEY, QueryRegistry,
};
use crate::smp::{
    SmpConnectionDetails, SmpMockConfig, SmpTdsPacketRecord, SmpTelemetryPublisher,
    run_smp_connection_with_publisher,
};
use bytes::BytesMut;
use native_tls::Identity;
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_native_tls::{TlsAcceptor, TlsStream};
use tracing::{debug, error, info, warn};

const FEDAUTH_CHALLENGE_STS_URL: &str = "https://login.microsoftonline.com/test-tenant/";
const FEDAUTH_CHALLENGE_SPN: &str = "https://database.windows.net/";

/// Outcome of [`ConnectionProcessor::wait_out_delay_or_attention`].
enum DelayOutcome {
    /// `delay` elapsed (or there was none); the caller should build and send
    /// its own response as usual.
    Elapsed,
    /// A client `Attention` interrupted the wait; send this acknowledgement
    /// instead of the caller's own response.
    Attention(BytesMut),
    /// The connection closed while the response was delayed. The caller must
    /// send nothing for this packet and return control to the outer read
    /// loop, which discovers the same EOF on its own next read exactly as an
    /// ordinary (non-delayed) close is observed — mirroring that shape
    /// instead of surfacing a `ProtocolError` that would skip past recording
    /// the connection (e.g. `connection_store.store`).
    Closed,
}

/// Configuration for connection redirection
///
/// When set, the server will redirect clients to a different endpoint
/// during the login phase instead of completing authentication.
#[derive(Debug, Clone)]
pub struct RedirectionConfig {
    /// The hostname to redirect clients to
    pub redirect_host: String,
    /// The port to redirect clients to
    pub redirect_port: u16,
    /// Route with Enhanced Routing (ENVCHANGE type 21) to this database, as a
    /// server does when the client advertises feature `0x0F`; clients that do
    /// not advertise it get plain routing.
    pub enhanced_database: Option<String>,
    /// `IsEnabled` byte acknowledging feature `0x0F` with an enhanced route;
    /// `None` omits the acknowledgement.
    pub enhanced_routing_ack: Option<u8>,
    /// Send that acknowledgement before the routing ENVCHANGE instead of after it.
    pub ack_before_routing: bool,
    /// Send LOGINACK before the route, as [MS-TDS] 2.2.7.9 requires. Cleared to
    /// model a server that routes without one.
    pub login_ack: bool,
    /// Routing ENVCHANGEs sent after the first, which [MS-TDS] 2.2.7.9 forbids:
    /// Enhanced Routing to each named database, plain routing for `None`.
    pub extra_routes: Vec<Option<String>>,
}

impl RedirectionConfig {
    /// Create a new redirection configuration
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            redirect_host: host.into(),
            redirect_port: port,
            enhanced_database: None,
            enhanced_routing_ack: None,
            ack_before_routing: false,
            login_ack: true,
            extra_routes: Vec::new(),
        }
    }

    /// Route clients to `database` on `host:port` with Enhanced Routing,
    /// acknowledging feature `0x0F` after the routing ENVCHANGE.
    pub fn enhanced(host: impl Into<String>, port: u16, database: impl Into<String>) -> Self {
        Self {
            enhanced_database: Some(database.into()),
            enhanced_routing_ack: Some(1),
            ..Self::new(host, port)
        }
    }
}

/// Per-connection processor that tracks all connection-specific state.
/// Each connection gets its own processor instance.
/// FedAuth and username/password authentication are always supported.
pub struct ConnectionProcessor {
    /// Unique per-connection id assigned at accept time
    conn_id: u64,
    /// Client socket address
    addr: SocketAddr,
    /// Whether the client has authenticated
    is_authenticated: bool,
    /// Access token received during FedAuth authentication (if any)
    received_token: Option<Vec<u8>>,
    /// User Agent received during authentication (if any)
    pub user_agent: Option<String>,
    /// ServerName received in the Login7 packet
    received_server_name: Option<String>,
    /// Database received in the Login7 packet
    received_database: Option<String>,
    /// FeatureExt ids the Login7 packet carried
    requested_feature_ids: Vec<u8>,
    /// MSAL FedAuth workflow byte received in the Login7 packet (if any)
    fedauth_workflow: Option<u8>,
    /// Whether the server is waiting for a follow-up FedAuthToken packet
    awaiting_fedauth_token: bool,
    /// Reference to the shared query registry
    query_registry: Arc<Mutex<QueryRegistry>>,
    /// Packet buffer for this connection
    buffer: BytesMut,
    /// First header and accumulated bodies of a login or request awaiting EOM.
    pending_batch: BytesMut,
    /// Optional redirection configuration
    redirection: Option<RedirectionConfig>,
    /// Shared store used to record connection state as soon as it is known
    connection_store: Option<Arc<Mutex<ConnectionStore>>>,
    /// The ALL_HEADERS TransactionDescriptor header — `(TransactionDescriptor,
    /// OutstandingRequestCount)` — recorded from every `SqlBatch`/`RpcRequest`
    /// this connection has sent, in order. See
    /// [`ConnectionInfo::transaction_descriptor_headers`].
    transaction_descriptor_headers: Vec<(u64, u32)>,
    /// See [`ConnectionInfo::transaction_manager_requests`].
    transaction_manager_requests: Vec<(u16, Option<u8>)>,
    /// Statements `sp_prepexec` prepared on this connection.
    prepared: PreparedPlans,
    /// The transaction and savepoint names TM requests set on this connection.
    transaction_names: TransactionNames,
    login_details: LoginDetails,
    /// SMP / MARS configuration for this connection.
    smp_config: SmpMockConfig,
    /// SMP / MARS telemetry recorded for this connection.
    smp_details: SmpConnectionDetails,
    /// Set after answering a query registered with
    /// [`QueryRegistry::close_connection_after`]; the connection loop then
    /// closes the socket.
    close_after_response: bool,
}

impl ConnectionProcessor {
    /// Create a new connection processor
    pub fn new(
        conn_id: u64,
        addr: SocketAddr,
        query_registry: Arc<Mutex<QueryRegistry>>,
        connection_store: Option<Arc<Mutex<ConnectionStore>>>,
    ) -> Self {
        Self::new_with_redirection(conn_id, addr, query_registry, connection_store, None)
    }

    /// Create a new connection processor with redirection configuration
    pub fn new_with_redirection(
        conn_id: u64,
        addr: SocketAddr,
        query_registry: Arc<Mutex<QueryRegistry>>,
        connection_store: Option<Arc<Mutex<ConnectionStore>>>,
        redirection: Option<RedirectionConfig>,
    ) -> Self {
        Self::new_with_config(
            conn_id,
            addr,
            query_registry,
            connection_store,
            redirection,
            SmpMockConfig::default(),
            false,
        )
    }

    pub(crate) fn new_with_config(
        conn_id: u64,
        addr: SocketAddr,
        query_registry: Arc<Mutex<QueryRegistry>>,
        connection_store: Option<Arc<Mutex<ConnectionStore>>>,
        redirection: Option<RedirectionConfig>,
        smp_config: SmpMockConfig,
        mars_negotiated: bool,
    ) -> Self {
        Self {
            conn_id,
            addr,
            is_authenticated: false,
            received_token: None,
            user_agent: None,
            received_server_name: None,
            received_database: None,
            requested_feature_ids: Vec::new(),
            fedauth_workflow: None,
            awaiting_fedauth_token: false,
            query_registry,
            buffer: BytesMut::with_capacity(4096),
            pending_batch: BytesMut::new(),
            redirection,
            connection_store,
            transaction_descriptor_headers: Vec::new(),
            transaction_manager_requests: Vec::new(),
            prepared: PreparedPlans::default(),
            transaction_names: TransactionNames::default(),
            login_details: LoginDetails::default(),
            smp_config,
            smp_details: SmpConnectionDetails {
                mars_negotiated,
                ..Default::default()
            },
            close_after_response: false,
        }
    }

    pub(crate) fn should_enter_smp(&self) -> bool {
        self.is_authenticated && self.redirection.is_none() && self.smp_details.mars_negotiated
    }

    /// Get the unique connection id
    pub(crate) fn conn_id(&self) -> u64 {
        self.conn_id
    }

    /// Whether the connection should close now that its closing query was answered.
    pub fn close_requested(&self) -> bool {
        self.close_after_response
    }

    /// Get the client address
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Check if the client is authenticated
    pub fn is_authenticated(&self) -> bool {
        self.is_authenticated
    }

    /// Get the received access token (raw bytes)
    pub fn received_token(&self) -> Option<&[u8]> {
        self.received_token.as_deref()
    }

    /// Get the ServerName received in the Login7 packet
    pub fn received_server_name(&self) -> Option<&str> {
        self.received_server_name.as_deref()
    }

    /// Get the database received in the Login7 packet
    pub fn received_database(&self) -> Option<&str> {
        self.received_database.as_deref()
    }

    /// Get the FeatureExt ids the Login7 packet carried
    pub fn requested_feature_ids(&self) -> &[u8] {
        &self.requested_feature_ids
    }

    /// Get the MSAL FedAuth workflow byte received in the Login7 packet
    pub fn fedauth_workflow(&self) -> Option<u8> {
        self.fedauth_workflow
    }

    /// Get the received access token as a UTF-16LE decoded string
    pub fn received_token_as_string(&self) -> Option<String> {
        self.received_token.as_ref().and_then(|bytes| {
            // Access tokens in TDS are UTF-16LE encoded
            if bytes.len() % 2 == 0 {
                let u16_chars: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|chunk| u16::from_le_bytes(*chunk))
                    .collect();
                String::from_utf16(&u16_chars).ok()
            } else {
                // Fallback to UTF-8 if not even length
                String::from_utf8(bytes.to_vec()).ok()
            }
        })
    }

    /// Get mutable access to the buffer for reading data
    pub fn buffer_mut(&mut self) -> &mut BytesMut {
        &mut self.buffer
    }

    /// Get the ALL_HEADERS TransactionDescriptor header recorded from every
    /// `SqlBatch`/`RpcRequest` this connection has sent so far, in order.
    pub fn transaction_descriptor_headers(&self) -> &[(u64, u32)] {
        &self.transaction_descriptor_headers
    }

    /// See [`ConnectionInfo::transaction_manager_requests`].
    pub fn transaction_manager_requests(&self) -> &[(u16, Option<u8>)] {
        &self.transaction_manager_requests
    }

    /// Upsert this connection's current state into the shared store.
    /// Called eagerly during login so tokens are visible to callers the
    /// moment the client's blocking LoginAck read returns.
    async fn record_to_store(&self) {
        if let Some(store) = &self.connection_store {
            store.lock().await.store(self);
        }
    }

    /// The TabularResult packet that completes a login: LOGINACK, the
    /// acknowledgements for the features Login7 requested, and DONE. A login
    /// finished after a FedAuth challenge uses it too, so it acknowledges the
    /// same features as a direct one.
    async fn login_response_packet(&self, fedauth: bool) -> BytesMut {
        // Session recovery and Data Classification share one FEATUREEXTACK
        // token, as SQL Server sends them.
        let mut acknowledged: Vec<(u8, Vec<u8>)> = Vec::new();
        let collation = {
            let registry = self.query_registry.lock().await;
            if self
                .requested_feature_ids
                .contains(&FEATURE_EXT_SESSION_RECOVERY)
                && registry.session_recovery()
            {
                acknowledged.push((FEATURE_EXT_SESSION_RECOVERY, Vec::new()));
            }
            if let Some(requested) = self.login_details.data_classification_requested {
                let version = match registry.data_classification_ack() {
                    DataClassificationAck::Requested => Some(requested),
                    DataClassificationAck::Version(version) => Some(version),
                    DataClassificationAck::Omitted => None,
                };
                if let Some(version) = version {
                    debug!("Acknowledging Data Classification v{version}");
                    acknowledged.push((FEATURE_EXT_DATA_CLASSIFICATION, vec![version, 1]));
                }
            }
            if self.requested_feature_ids.contains(&FEATURE_EXT_JSON)
                && let Some(payload) = registry.json_ack()
            {
                acknowledged.push((FEATURE_EXT_JSON, payload.to_vec()));
            }
            registry.login_collation()
        };

        let mut response = build_login_ack_with_version_and_collation(
            self.smp_config.login_ack_tds_version,
            self.smp_config.prelogin_major_version,
            collation,
        );
        if fedauth {
            debug!("Including FeatureExtAck for FedAuth");
            response.extend_from_slice(&build_feature_ext_ack_fedauth());
        }
        if !acknowledged.is_empty() {
            response.extend_from_slice(&build_feature_ext_ack(&acknowledged));
        }
        response.extend_from_slice(&build_done_token(0));

        frame_message(PacketType::TabularResult, response)
    }

    /// Waits out `delay` (if any) before a registered response is sent,
    /// interruptibly: races the delay against reading more bytes from
    /// `socket`, so a client-sent `Attention` arriving mid-delay is answered
    /// immediately instead of sitting unread until the delay elapses.
    ///
    /// See [`DelayOutcome`] for what each caller must do with the result.
    async fn wait_out_delay_or_attention<S>(
        &mut self,
        socket: &mut S,
        delay: Option<Duration>,
        first_id: u8,
        allow_smp_prefix: bool,
    ) -> Result<DelayOutcome, ProtocolError>
    where
        S: AsyncRead + Unpin + Send,
    {
        let Some(delay) = delay else {
            return Ok(DelayOutcome::Elapsed);
        };
        debug!(?delay, "Delaying response");
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            if let Some(ack) = self.try_take_attention(first_id, allow_smp_prefix)? {
                debug!("Attention arrived during delay; abandoning the delayed response");
                self.delay_attention_ack().await;
                return Ok(DelayOutcome::Attention(ack));
            }
            tokio::select! {
                () = &mut sleep => return Ok(DelayOutcome::Elapsed),
                read_result = socket.read_buf(&mut self.buffer) => {
                    let n = read_result?;
                    if n == 0 {
                        debug!("Connection closed while a response was delayed");
                        return Ok(DelayOutcome::Closed);
                    }
                    // Next iteration inspects self.buffer via try_take_attention.
                }
            }
        }
    }

    async fn delay_attention_ack(&self) {
        let delay = self
            .query_registry
            .lock()
            .await
            .get(ATTENTION_DELAY_KEY)
            .and_then(|response| response.delay);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
    }

    /// Records `packet_body`'s ALL_HEADERS TransactionDescriptor header (if
    /// present) in [`Self::transaction_descriptor_headers`], so a test can
    /// assert a client honored MS-TDS 2.2.5.3.2 — "The TransactionDescriptor
    /// MUST be 0, and OutstandingRequestCount MUST be 1 if the connection is
    /// operating in AutoCommit mode" — for every `SqlBatch`/`RpcRequest` it
    /// sent. Purely observational: never affects the response sent back.
    fn record_transaction_descriptor_header(&mut self, packet_body: &[u8]) {
        if let Some(header) = parse_transaction_descriptor_header(packet_body) {
            self.transaction_descriptor_headers.push(header);
        }
    }

    /// Process a single packet from the buffer and return the response.
    ///
    /// `socket` is used only when a registered response carries an artificial
    /// `delay` (see [`QueryResponse::with_delay`](crate::query_response::QueryResponse::with_delay)):
    /// the wait is raced against reading more bytes from the same connection,
    /// so a client-sent `Attention` arriving mid-delay is answered immediately
    /// instead of queuing unread until the delay elapses — mirroring a real
    /// SQL Server, which can cancel a blocked request rather than only ever
    /// finishing it.
    pub async fn process_packet<S>(
        &mut self,
        socket: &mut S,
    ) -> Result<Option<BytesMut>, ProtocolError>
    where
        S: AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
    {
        let (header, packet_data) = loop {
            if self.buffer.len() < PACKET_HEADER_SIZE {
                return Ok(None);
            }

            // An unparsable header never completes, so close the connection
            // rather than wait on it.
            let header = PacketHeader::parse(&mut &self.buffer[..])?;

            if self.buffer.len() < header.length as usize {
                debug!(
                    "Incomplete packet: have {} bytes, need {}",
                    self.buffer.len(),
                    header.length
                );
                return Ok(None);
            }

            let packet_data = self.buffer.split_to(header.length as usize);

            // MS-TDS 2.2.1.7: an unfinished multi-packet request must finish
            // (with EOM or EOM | IGNORE) before any other packet type arrives.
            if !self.pending_batch.is_empty() && self.pending_batch[0] != header.packet_type as u8 {
                let pending_type = self.pending_batch[0];
                self.pending_batch.clear();
                let message = if header.packet_type == PacketType::Attention {
                    "ATTENTION in the middle of a request message (MS-TDS 2.2.1.7)".to_string()
                } else {
                    format!(
                        "{:?} packet in the middle of a 0x{:02x} message",
                        header.packet_type, pending_type
                    )
                };
                return Err(ProtocolError::Protocol(message));
            }

            // A message larger than the packet size spans several packets, and
            // only the last carries EOM (MS-TDS 2.2.3.1.2). Answer once, for the
            // whole message: a LOGIN7 or FEDAUTH_TOKEN answered early would
            // authenticate a partial login and, under MARS, hand its
            // continuation packets to the SMP engine.
            let request = matches!(
                header.packet_type,
                PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
            );
            if request
                || matches!(
                    header.packet_type,
                    PacketType::Login7 | PacketType::FedAuthToken
                )
            {
                if request && header.status.is_ignore() {
                    // MS-TDS 2.2.1.7: the server discards a withdrawn request
                    // and answers with a single DONE carrying DONE_ERROR.
                    self.pending_batch.clear();
                    let done = crate::protocol::build_done_token_with_status(0x0002, 0); // DONE_ERROR
                    return Ok(Some(frame_message(PacketType::TabularResult, done)));
                }
                // Only LOGIN7 has a length limit (MS-TDS 2.2.6.4), checked before
                // buffering so one without EOM can't grow unbounded. Batches and RPCs
                // have none: SQL Server allows a batch of 65,536 packets.
                let login_len = self.pending_batch.len().saturating_sub(PACKET_HEADER_SIZE)
                    + packet_data.len()
                    - PACKET_HEADER_SIZE;
                if header.packet_type == PacketType::Login7 && login_len > MAX_LOGIN7_SIZE {
                    self.pending_batch.clear();
                    return Err(ProtocolError::Protocol(format!(
                        "LOGIN7 exceeds {MAX_LOGIN7_SIZE} bytes (MS-TDS 2.2.6.4)"
                    )));
                }
                if !header.status.is_end_of_message() {
                    if self.pending_batch.is_empty() {
                        self.pending_batch.extend_from_slice(&packet_data);
                    } else {
                        self.pending_batch
                            .extend_from_slice(&packet_data[PACKET_HEADER_SIZE..]);
                    }
                    continue;
                }
                if !self.pending_batch.is_empty() {
                    let mut batch = std::mem::take(&mut self.pending_batch);
                    batch.extend_from_slice(&packet_data[PACKET_HEADER_SIZE..]);
                    break (header, batch);
                }
            }
            break (header, packet_data);
        };

        // A reassembled request keeps its first header, which carries RESETCONNECTION.
        let reset_requested = self.is_authenticated
            && matches!(
                header.packet_type,
                PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
            )
            && packet_data[1] & 0x18 != 0;
        if reset_requested {
            self.prepared.clear_plans();
        }
        let mut reset_ack_pending = reset_requested
            && !self.smp_config.omit_reset_connection_ack
            && self.query_registry.lock().await.reset_connection_ack();

        // MS-TDS 2.2.5.3.3: reject Trace Activity headers when negotiated TDS < 7.4,
        // matching smp/dispatch.rs while preserving any owed RESETCONNECTION ENVCHANGE.
        // Like smp/dispatch.rs, close on a malformed transaction manager payload
        // before it changes transaction state; `PreparedPlans::answer` closes on a
        // malformed RPC.
        let mut trace_rejection = None;
        if self.is_authenticated
            && matches!(
                header.packet_type,
                PacketType::SqlBatch | PacketType::RpcRequest | PacketType::TransactionManager
            )
        {
            let mut check = check_request_body(
                header.packet_type,
                &packet_data[PACKET_HEADER_SIZE..],
                self.smp_config.login_ack_tds_version,
            );
            trace_rejection = check.rejection;
            if trace_rejection.is_none()
                && check.tm_payload_invalid
                && let Some(breach) = check.breaches.pop()
            {
                return Err(ProtocolError::Protocol(format!(
                    "{:?} message {breach}",
                    header.packet_type
                )));
            }
        }

        // Process the packet and build response
        let response = if let Some(rejection) = trace_rejection {
            Some(build_error_response(rejection))
        } else {
            match header.packet_type {
                PacketType::Login7 => {
                    debug!("Handling Login7 from {}", self.addr);

                    let delay = self
                        .query_registry
                        .lock()
                        .await
                        .get(LOGIN_DELAY_KEY)
                        .and_then(|r| r.delay);
                    let allow_smp_prefix =
                        self.smp_details.mars_negotiated && self.redirection.is_none();
                    match self
                        .wait_out_delay_or_attention(socket, delay, 1, allow_smp_prefix)
                        .await?
                    {
                        DelayOutcome::Attention(ack) => return Ok(Some(ack)),
                        DelayOutcome::Closed => return Ok(None),
                        DelayOutcome::Elapsed => {}
                    }

                    // Parse Login7 packet body (skip header) for authentication info
                    let packet_body = &packet_data[PACKET_HEADER_SIZE..];
                    let (auth_info, recovery) = parse_login7(packet_body);
                    self.user_agent = auth_info.user_agent.clone();

                    // Log the server name sent by client (important for verifying redirection behavior)
                    if let Some(ref server_name) = auth_info.server_name {
                        info!(
                            "Login7 from {}: client sent ServerName={:?}",
                            self.addr, server_name
                        );
                    } else {
                        info!("Login7 from {}: no ServerName in packet", self.addr);
                    }

                    // Store the server name for test verification
                    self.received_server_name = auth_info.server_name.clone();
                    self.received_database = auth_info.database.clone();
                    self.requested_feature_ids = auth_info.feature_ids.clone();
                    self.fedauth_workflow = auth_info.fedauth_workflow;
                    self.login_details = LoginDetails {
                        data_classification_requested: auth_info.data_classification_version,
                        recovery_login: recovery.carries_session_state,
                        recovery_database: recovery.database,
                        read_only_intent: packet_body
                            .get(26)
                            .is_some_and(|flags| flags & 0x20 != 0),
                        // ibAtchDBFile/cchAtchDBFile is at byte 82 (MS-TDS 2.2.6.4).
                        attach_db_file: read_login7_string(packet_body, 82),
                        attach_db_file_units: packet_body
                            .get(84..86)
                            .and_then(|bytes| bytes.try_into().ok())
                            .map(u16::from_le_bytes),
                    };

                    // Check if redirection is configured
                    if let Some(ref redir) = self.redirection {
                        self.awaiting_fedauth_token = false;
                        self.is_authenticated = true;
                        // Like a real server, route by database and acknowledge
                        // feature 0x0F only for clients that advertise Enhanced Routing.
                        let enhanced_routing = auth_info
                            .feature_ids
                            .contains(&FEATURE_EXT_ENHANCED_ROUTING);
                        let enhanced_database = redir
                            .enhanced_database
                            .as_deref()
                            .filter(|_| enhanced_routing);
                        // Redirect the client to a different server
                        info!(
                            "Redirecting client {} to {}:{} (database {:?})",
                            self.addr, redir.redirect_host, redir.redirect_port, enhanced_database
                        );
                        let routes: Vec<Option<&str>> = std::iter::once(enhanced_database)
                            .chain(redir.extra_routes.iter().map(Option::as_deref))
                            .collect();
                        let response = build_routing_login_response(
                            &redir.redirect_host,
                            redir.redirect_port,
                            &routes,
                            redir.login_ack,
                            redir.enhanced_routing_ack.filter(|_| enhanced_routing),
                            redir.ack_before_routing,
                        );
                        self.record_to_store().await;
                        Some(response)
                    } else if auth_info.has_fedauth && auth_info.access_token_bytes.is_none() {
                        self.awaiting_fedauth_token = true;
                        self.is_authenticated = false;
                        debug!(
                            "FedAuth login without inline token from {}; sending challenge",
                            self.addr
                        );
                        Some(build_fedauth_challenge_response(
                            FEDAUTH_CHALLENGE_STS_URL,
                            FEDAUTH_CHALLENGE_SPN,
                        ))
                    } else {
                        self.awaiting_fedauth_token = false;
                        self.is_authenticated = true;

                        if auth_info.has_fedauth {
                            let token_len = auth_info
                                .access_token_bytes
                                .as_ref()
                                .map(|v| v.len())
                                .unwrap_or(0);
                            debug!(
                                "FedAuth detected with {} byte token from {}",
                                token_len, self.addr
                            );

                            if let Some(token_bytes) = auth_info.access_token_bytes {
                                debug!(
                                    "Stored access token ({} bytes) from {} for verification",
                                    token_bytes.len(),
                                    self.addr
                                );
                                self.received_token = Some(token_bytes);
                            }
                        }

                        // Build response with LoginAck + optional FeatureExtAck + Done
                        self.record_to_store().await;
                        Some(self.login_response_packet(auth_info.has_fedauth).await)
                    }
                }

                PacketType::FedAuthToken => {
                    if !self.awaiting_fedauth_token {
                        warn!(
                            "Received unexpected FedAuthToken packet from {} without challenge",
                            self.addr
                        );
                        Some(build_error_response("Unexpected FedAuth token"))
                    } else {
                        debug!("Handling FedAuthToken from {}", self.addr);
                        let packet_body = &packet_data[PACKET_HEADER_SIZE..];

                        match parse_fedauth_token(packet_body) {
                            Ok(token_bytes) => {
                                debug!(
                                    "Stored challenged access token ({} bytes) from {}",
                                    token_bytes.len(),
                                    self.addr
                                );
                                self.received_token = Some(token_bytes);
                                self.awaiting_fedauth_token = false;
                                self.is_authenticated = true;

                                self.record_to_store().await;
                                Some(self.login_response_packet(true).await)
                            }
                            Err(e) => {
                                warn!("Failed to parse FedAuthToken from {}: {}", self.addr, e);
                                self.awaiting_fedauth_token = false;
                                Some(build_error_response(&format!("FedAuth parse error: {}", e)))
                            }
                        }
                    }
                }

                PacketType::SqlBatch => {
                    if !self.is_authenticated {
                        warn!(
                            "Received SQL batch from {} before authentication",
                            self.addr
                        );
                        Some(build_error_response("Not authenticated"))
                    } else {
                        debug!("Handling SQL batch from {}", self.addr);

                        // Extract packet body (skip header)
                        let packet_body = &packet_data[PACKET_HEADER_SIZE..];
                        self.record_transaction_descriptor_header(packet_body);
                        self.record_to_store().await;

                        // Parse SQL
                        match parse_sql_batch(packet_body) {
                            Ok(sql) => {
                                info!("Executing SQL from {}: {}", self.addr, sql);

                                // Look up query in registry. Cloned so the lock is
                                // released before any artificial delay below.
                                let (update_count, registered) = {
                                    let registry = self.query_registry.lock().await;
                                    let registered = registry.get(&sql).cloned().map(|r| {
                                        (
                                            r,
                                            registry.data_classification(&sql).to_vec(),
                                            registry.following_result_sets(&sql).to_vec(),
                                            registry.trailing_info(&sql).to_vec(),
                                        )
                                    });
                                    (registry.update_count(&sql), registered)
                                };
                                // `set_update_count` rejects non-delay response fields, so
                                // only an empty response's delay, env changes, and close
                                // policy are consulted here.
                                let answer = match (update_count, registered) {
                                    (Some(rows), registered) => Some((
                                        registered.and_then(|(response, ..)| response.delay),
                                        build_update_count_response(rows),
                                    )),
                                    (
                                        None,
                                        Some((
                                            response_data,
                                            data_classification,
                                            following_result_sets,
                                            trailing_info,
                                        )),
                                    ) => Some((
                                        response_data.delay,
                                        build_query_results(
                                            &response_data,
                                            &data_classification,
                                            &following_result_sets,
                                            &trailing_info,
                                        ),
                                    )),
                                    (None, None) => None,
                                };
                                if let Some((delay, packet)) = answer {
                                    info!("Found registered response for query");
                                    match self
                                        .wait_out_delay_or_attention(socket, delay, 1, false)
                                        .await?
                                    {
                                        DelayOutcome::Attention(ack) => Some(ack),
                                        DelayOutcome::Closed => None,
                                        DelayOutcome::Elapsed => {
                                            let registry = self.query_registry.lock().await;
                                            self.close_after_response =
                                                registry.closes_connection_after(&sql);
                                            Some(prepend_env_changes(
                                                packet,
                                                registry.database_change(&sql),
                                                registry.language_change(&sql),
                                            ))
                                        }
                                    }
                                } else {
                                    info!("No registered response, returning empty result");
                                    // Return DONE token
                                    let response = build_done_token(0);

                                    let total_length = (PACKET_HEADER_SIZE + response.len()) as u16;
                                    let mut packet = BytesMut::with_capacity(total_length as usize);
                                    let resp_header = PacketHeader::new(
                                        PacketType::TabularResult,
                                        total_length,
                                        1,
                                    );
                                    resp_header.write(&mut packet);
                                    packet.extend_from_slice(&response);

                                    let registry = self.query_registry.lock().await;
                                    self.close_after_response =
                                        registry.closes_connection_after(&sql);
                                    Some(prepend_env_changes(
                                        packet,
                                        registry.database_change(&sql),
                                        registry.language_change(&sql),
                                    ))
                                }
                            }
                            Err(e) => {
                                warn!("Failed to parse SQL batch from {}: {}", self.addr, e);
                                Some(build_error_response(&format!("Parse error: {}", e)))
                            }
                        }
                    }
                }

                PacketType::RpcRequest => {
                    if !self.is_authenticated {
                        warn!(
                            "Received RPC request from {} before authentication",
                            self.addr
                        );
                        Some(build_error_response("Not authenticated"))
                    } else {
                        debug!("Handling RPC request from {}", self.addr);
                        let packet_body = &packet_data[PACKET_HEADER_SIZE..];
                        self.record_transaction_descriptor_header(packet_body);
                        self.record_to_store().await;

                        let answer = self
                            .prepared
                            .answer(packet_body, &*self.query_registry.lock().await)?;
                        match self
                            .wait_out_delay_or_attention(socket, answer.delay, 1, false)
                            .await?
                        {
                            DelayOutcome::Attention(ack) => Some(ack),
                            DelayOutcome::Closed => None,
                            DelayOutcome::Elapsed => Some(answer.response),
                        }
                    }
                }

                PacketType::Attention => {
                    debug!("Handling Attention from {}", self.addr);
                    self.delay_attention_ack().await;
                    Some(build_attention_ack_packet())
                }

                PacketType::TransactionManager => {
                    // Clients that connect with autocommit disabled (the default for
                    // Python DB-API drivers) issue a TransactionManager request to
                    // begin a transaction right after login. Answer it so their
                    // connection setup can complete instead of blocking forever.
                    let packet_body = &packet_data[PACKET_HEADER_SIZE..];
                    let request_type = parse_transaction_manager_request(packet_body).unwrap_or(0);
                    let flags = parse_transaction_manager_flags(packet_body);
                    debug!(
                        "Handling TransactionManager request (type {}) from {}",
                        request_type, self.addr
                    );
                    self.transaction_manager_requests
                        .push((request_type, flags));
                    self.record_to_store().await;

                    let answer = {
                        let registry = self.query_registry.lock().await;
                        let how = self.transaction_names.decide(
                            &registry,
                            request_type,
                            packet_body,
                            false,
                        );
                        answer_transaction_manager_request(&registry, request_type, flags, &how)
                    };
                    match self
                        .wait_out_delay_or_attention(socket, answer.delay, 1, false)
                        .await?
                    {
                        DelayOutcome::Attention(ack) => Some(ack),
                        DelayOutcome::Closed => None,
                        DelayOutcome::Elapsed => {
                            let mut tokens = answer.tokens;
                            if reset_ack_pending {
                                let mut acked = build_reset_connection_envchange_token();
                                acked.extend_from_slice(&tokens);
                                tokens = acked;
                                reset_ack_pending = false;
                            }
                            let mut first_id = 1;
                            if let Some(delay) = answer.completion_delay {
                                let begun =
                                    tokens.split_to(tokens.len() - build_done_token(0).len());
                                let (packets, next_id) = frame_packets(
                                    PacketType::TabularResult,
                                    &begun,
                                    first_id,
                                    false,
                                );
                                socket.write_all(&packets).await?;
                                socket.flush().await?;
                                first_id = next_id;
                                match self
                                    .wait_out_delay_or_attention(
                                        socket,
                                        Some(delay),
                                        first_id,
                                        false,
                                    )
                                    .await?
                                {
                                    DelayOutcome::Attention(ack) => Some(ack),
                                    DelayOutcome::Closed => None,
                                    DelayOutcome::Elapsed => Some(
                                        frame_packets(
                                            PacketType::TabularResult,
                                            &tokens,
                                            first_id,
                                            true,
                                        )
                                        .0,
                                    ),
                                }
                            } else {
                                Some(
                                    frame_packets(
                                        PacketType::TabularResult,
                                        &tokens,
                                        first_id,
                                        true,
                                    )
                                    .0,
                                )
                            }
                        }
                    }
                }

                other => {
                    warn!("Unexpected packet type {:?} from {}", other, self.addr);
                    return Err(ProtocolError::Protocol(format!(
                        "Unexpected packet type {other:?}"
                    )));
                }
            }
        };

        let response = if reset_ack_pending {
            response.map(prepend_reset_connection_ack)
        } else {
            response
        };
        if let Some(response) = &response {
            debug_assert_packets_fit(response);
        }

        Ok(response)
    }

    /// Checks whether a complete `Attention` (0x06) packet is now sitting at
    /// the front of the buffer — having arrived while [`process_packet`]
    /// was racing a delayed response against further reads — and, if so,
    /// consumes it and returns its acknowledgment packet numbered from
    /// `first_id`. Returns `Ok(None)` without consuming anything when the
    /// buffer holds an incomplete packet, a TDS packet of any other type, or,
    /// once a MARS login may hand off to `[MC-SMP]` (`allow_smp_prefix`), any
    /// bytes not starting an `Attention` packet: the SMP engine validates
    /// those, so a malformed frame is recorded as a violation rather than
    /// misparsed as a TDS header.
    ///
    /// [`process_packet`]: Self::process_packet
    fn try_take_attention(
        &mut self,
        first_id: u8,
        allow_smp_prefix: bool,
    ) -> Result<Option<BytesMut>, ProtocolError> {
        if self.buffer.len() < PACKET_HEADER_SIZE {
            return Ok(None);
        }
        // MS-TDS 2.2.3.1.1 / 4.10: ATTENTION is header-only. A bad SMP SMID
        // can also be 0x06; leave it for SMP unless the length matches too.
        if allow_smp_prefix && !matches!(&self.buffer[..], [0x06, _, 0, 8, ..]) {
            return Ok(None);
        }
        let header = PacketHeader::parse(&mut &self.buffer[..])?;
        if header.packet_type != PacketType::Attention || self.buffer.len() < header.length as usize
        {
            return Ok(None);
        }
        let _ = self.buffer.split_to(header.length as usize);
        Ok(Some(build_attention_ack_packet_from(first_id)))
    }
}

/// Store for captured connection processors.
/// Snapshots are available during processing and after connections complete.
#[derive(Debug, Default)]
pub struct ConnectionStore {
    /// Connection info keyed by unique connection id, ordered so that
    /// iteration and `.values().last()` yield the most recent connection.
    connections: BTreeMap<u64, ConnectionInfo>,
    /// Login7 details beyond [`ConnectionInfo`], under the same ids. Held
    /// apart so the published `ConnectionInfo` keeps its shape.
    login_details: BTreeMap<u64, LoginDetails>,
    /// SMP / MARS telemetry per connection id.
    smp_details: BTreeMap<u64, SmpConnectionDetails>,
    closed_transports: BTreeSet<u64>,
}

/// Login7 details captured for a connection, read with
/// [`ConnectionStore::login_details`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoginDetails {
    /// Data Classification version the client requested in Login7, if any.
    pub data_classification_requested: Option<u8>,
    /// Whether Login7 carried session-recovery state, i.e. was a reconnect.
    pub recovery_login: bool,
    /// Database a reconnect asked to return to, when it differs from the
    /// initial one (`SessionRecoveryDataToBe`, MS-TDS 2.2.6.4 SESSIONRECOVERY).
    pub recovery_database: Option<String>,
    /// Whether Login7 set `fReadOnlyIntent` (TypeFlags `0x20`, MS-TDS 2.2.6.4).
    pub read_only_intent: bool,
    /// Login7 `AttachDBFile`, absent when the client sent none.
    pub attach_db_file: Option<String>,
    /// Raw Login7 `cchAtchDBFile` in UTF-16 code units, if the field is present.
    pub attach_db_file_units: Option<u16>,
}

/// Snapshot of received authentication and request state.
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    /// Client socket address
    pub addr: SocketAddr,
    /// Access token received (if any)
    pub received_token: Option<Vec<u8>>,
    /// Whether the client authenticated successfully
    pub authenticated: bool,
    /// User Agent received during authentication (if any)
    pub user_agent: Option<String>,
    /// ServerName received in the Login7 packet
    pub received_server_name: Option<String>,
    /// Database received in the Login7 packet
    pub received_database: Option<String>,
    /// FeatureExt ids the Login7 packet carried, in order
    pub requested_feature_ids: Vec<u8>,
    /// MSAL FedAuth workflow byte received in the Login7 packet (if any)
    pub fedauth_workflow: Option<u8>,
    /// The ALL_HEADERS TransactionDescriptor header — `(TransactionDescriptor,
    /// OutstandingRequestCount)` — recorded from every `SqlBatch`/`RpcRequest`
    /// this connection has sent, in order. Lets a test assert a client
    /// honored MS-TDS 2.2.5.3.2 — the invariant that autocommit requests
    /// (`TransactionDescriptor == 0`) must carry `OutstandingRequestCount ==
    /// 1` — without the mock server itself enforcing it.
    pub transaction_descriptor_headers: Vec<(u64, u32)>,
    /// Every TransactionManager request, in order, as `(RequestType,
    /// XACT_FLAGS)`; the flags are present only for commit and rollback.
    pub transaction_manager_requests: Vec<(u16, Option<u8>)>,
}

impl ConnectionInfo {
    /// Get the received access token as a UTF-16LE decoded string
    pub fn received_token_as_string(&self) -> Option<String> {
        self.received_token.as_ref().and_then(|bytes| {
            if bytes.len() % 2 == 0 {
                let u16_chars: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|chunk| u16::from_le_bytes(*chunk))
                    .collect();
                String::from_utf16(&u16_chars).ok()
            } else {
                String::from_utf8(bytes.to_vec()).ok()
            }
        })
    }
    /// Get the user agent received during authentication
    pub fn received_user_agent(&self) -> Option<String> {
        self.user_agent.clone()
    }
}

/// Borrowed login-phase metadata shared by [`ConnectionStore::store`] and
/// [`ConnectionStore::publish_smp_update`] so re-seeding after
/// [`ConnectionStore::clear`] clones login fields only when needed.
pub(crate) struct ConnectionSnapshotSeed<'a> {
    addr: SocketAddr,
    received_token: Option<&'a [u8]>,
    authenticated: bool,
    user_agent: Option<&'a str>,
    received_server_name: Option<&'a str>,
    received_database: Option<&'a str>,
    requested_feature_ids: &'a [u8],
    fedauth_workflow: Option<u8>,
    login_details: &'a LoginDetails,
}

impl<'a> ConnectionSnapshotSeed<'a> {
    fn from_processor(processor: &'a ConnectionProcessor) -> Self {
        Self {
            addr: processor.addr,
            received_token: processor.received_token.as_deref(),
            authenticated: processor.is_authenticated,
            user_agent: processor.user_agent.as_deref(),
            received_server_name: processor.received_server_name.as_deref(),
            received_database: processor.received_database.as_deref(),
            requested_feature_ids: &processor.requested_feature_ids,
            fedauth_workflow: processor.fedauth_workflow,
            login_details: &processor.login_details,
        }
    }

    fn to_connection_info(
        &self,
        tx_headers: &[(u64, u32)],
        tm_requests: &[(u16, Option<u8>)],
    ) -> ConnectionInfo {
        ConnectionInfo {
            addr: self.addr,
            received_token: self.received_token.map(|t| t.to_vec()),
            authenticated: self.authenticated,
            user_agent: self.user_agent.map(str::to_string),
            received_server_name: self.received_server_name.map(str::to_string),
            received_database: self.received_database.map(str::to_string),
            requested_feature_ids: self.requested_feature_ids.to_vec(),
            fedauth_workflow: self.fedauth_workflow,
            transaction_descriptor_headers: tx_headers.to_vec(),
            transaction_manager_requests: tm_requests.to_vec(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SmpPublishKind {
    Delta,
    Reseed,
}

impl ConnectionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Upsert connection info keyed by the connection's unique id.
    /// Called during login, request processing, and connection teardown.
    pub fn store(&mut self, processor: &ConnectionProcessor) {
        let seed = ConnectionSnapshotSeed::from_processor(processor);
        self.seed_smp_connection(
            processor.conn_id(),
            &seed,
            &processor.smp_details,
            processor.transaction_descriptor_headers(),
            processor.transaction_manager_requests(),
        );
    }

    fn has_connection(&self, conn_id: u64) -> bool {
        self.connections.contains_key(&conn_id)
            && self.login_details.contains_key(&conn_id)
            && self.smp_details.contains_key(&conn_id)
    }

    fn seed_smp_connection(
        &mut self,
        conn_id: u64,
        seed: &ConnectionSnapshotSeed<'_>,
        details: &SmpConnectionDetails,
        tx_headers: &[(u64, u32)],
        tm_requests: &[(u16, Option<u8>)],
    ) {
        self.connections
            .insert(conn_id, seed.to_connection_info(tx_headers, tm_requests));
        self.login_details
            .insert(conn_id, seed.login_details.clone());
        self.smp_details.insert(conn_id, details.clone());
    }

    /// Publishes an SMP frame update in `O(1)` when `conn_id` is still present
    /// in every map, or re-seeds a coherent snapshot across `connections`,
    /// `login_details`, and `smp_details` once after [`Self::clear`].
    pub(crate) fn publish_smp_update(
        &mut self,
        conn_id: u64,
        seed: &ConnectionSnapshotSeed<'_>,
        cursor: &mut SmpPublishedCursor,
        details: &SmpConnectionDetails,
        tx_headers: &[(u64, u32)],
        tm_requests: &[(u16, Option<u8>)],
    ) -> SmpPublishKind {
        if self.has_connection(conn_id) {
            let delta = cursor.take_delta(details, tx_headers, tm_requests);
            self.apply_smp_delta(conn_id, delta);
            SmpPublishKind::Delta
        } else {
            cursor.reset_to(details, tx_headers, tm_requests);
            self.seed_smp_connection(conn_id, seed, details, tx_headers, tm_requests);
            SmpPublishKind::Reseed
        }
    }

    pub(crate) fn apply_smp_delta(&mut self, conn_id: u64, delta: SmpTelemetryDelta) {
        let entry = self.smp_details.entry(conn_id).or_default();
        entry.mars_negotiated = delta.mars_negotiated;
        entry.smp_syn_count = delta.smp_syn_count;
        entry.smp_fin_count = delta.smp_fin_count;
        entry.reset_connection_count = delta.reset_connection_count;
        entry.fin_sids.extend(delta.fin_sids);
        entry
            .fins_on_active_requests
            .extend(delta.fins_on_active_requests);
        entry.opened_sids.extend(delta.opened_sids);
        entry.tds_packets.extend(delta.tds_packets);
        entry.syn_windows.extend(delta.syn_windows);
        entry.client_acks.extend(delta.client_acks);
        entry.protocol_violations.extend(delta.protocol_violations);
        entry.rpc_calls.extend(delta.rpc_calls);
        entry
            .tm_requests_beside_pending
            .extend(delta.tm_requests_beside_pending);
        if let Some(info) = self.connections.get_mut(&conn_id) {
            info.transaction_descriptor_headers.extend(delta.tx_headers);
            info.transaction_manager_requests.extend(delta.tm_requests);
        }
    }

    /// Get connection info by connection id
    pub fn get(&self, conn_id: u64) -> Option<&ConnectionInfo> {
        self.connections.get(&conn_id)
    }

    /// Login7 details for a connection id
    pub fn login_details(&self, conn_id: u64) -> Option<&LoginDetails> {
        self.login_details.get(&conn_id)
    }

    /// SMP / MARS telemetry for a connection id
    pub fn smp_details(&self, conn_id: u64) -> Option<&SmpConnectionDetails> {
        self.smp_details.get(&conn_id)
    }

    /// Whether the connection handler has finished and released its transport.
    /// Request snapshots can be published before this becomes true.
    pub fn is_transport_closed(&self, conn_id: u64) -> bool {
        self.closed_transports.contains(&conn_id)
    }

    /// Get all connection infos
    pub fn all(&self) -> &BTreeMap<u64, ConnectionInfo> {
        &self.connections
    }

    /// Get the count of stored connections
    pub fn count(&self) -> usize {
        self.connections.len()
    }

    /// Clear all stored connections. Any still-live connection re-seeds its
    /// cumulative snapshot on its next published request or SMP frame.
    pub fn clear(&mut self) {
        self.connections.clear();
        self.login_details.clear();
        self.smp_details.clear();
        self.closed_transports.clear();
    }
}

/// Mock TDS Server
///
/// The server always supports both FedAuth (access token) and username/password authentication.
/// TLS encryption is optional and controlled by providing a TLS identity.
pub struct MockTdsServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    query_registry: Arc<Mutex<QueryRegistry>>,
    tls_acceptor: Option<TlsAcceptor>,
    /// If true, use TDS 8.0 strict mode where TLS starts immediately
    strict_mode: bool,
    /// Store for captured connection info (for test verification)
    connection_store: Arc<Mutex<ConnectionStore>>,
    /// Optional redirection configuration for testing client redirection behavior
    redirection: Option<RedirectionConfig>,
    /// SMP / MARS configuration for mock server negotiation and fault injection
    smp_config: SmpMockConfig,
    /// Monotonic counter assigning a unique id to each accepted connection
    connection_counter: Arc<AtomicU64>,
}

impl MockTdsServer {
    /// Create a new mock TDS server without TLS encryption.
    /// FedAuth and username/password authentication are always supported.
    pub async fn new(addr: &str) -> Result<Self, std::io::Error> {
        Self::new_internal(addr, None, false, None).await
    }

    /// Create a new mock TDS server with connection redirection.
    /// When configured, the server will redirect clients to a different endpoint
    /// during login instead of completing authentication.
    ///
    /// # Arguments
    /// * `addr` - Address to bind to (e.g., "127.0.0.1:1433")
    /// * `redirect_host` - The hostname to redirect clients to
    /// * `redirect_port` - The port to redirect clients to
    pub async fn new_with_redirection(
        addr: &str,
        redirect_host: impl Into<String>,
        redirect_port: u16,
    ) -> Result<Self, std::io::Error> {
        Self::new_with_redirection_config(
            addr,
            RedirectionConfig::new(redirect_host, redirect_port),
        )
        .await
    }

    /// Create a new mock TDS server that redirects clients as `config`
    /// describes, including Enhanced Routing.
    pub async fn new_with_redirection_config(
        addr: &str,
        config: RedirectionConfig,
    ) -> Result<Self, std::io::Error> {
        Self::new_internal(addr, None, false, Some(config)).await
    }

    /// Create a new mock TDS server with optional TLS support (TDS 7.4 style).
    /// FedAuth and username/password authentication are always supported.
    ///
    /// # Arguments
    /// * `addr` - Address to bind to (e.g., "127.0.0.1:1433")
    /// * `identity` - Optional TLS identity for encryption. If None, TLS is disabled.
    pub async fn new_with_tls(
        addr: &str,
        identity: Option<Identity>,
    ) -> Result<Self, std::io::Error> {
        Self::new_internal(addr, identity, false, None).await
    }

    /// Create a new mock TDS server with strict/TDS 8.0 mode.
    /// In strict mode, TLS handshake happens immediately before any TDS packets.
    /// FedAuth and username/password authentication are always supported.
    ///
    /// # Arguments
    /// * `addr` - Address to bind to (e.g., "127.0.0.1:1433")
    /// * `identity` - TLS identity for encryption (required for strict mode)
    pub async fn new_with_strict_tls(
        addr: &str,
        identity: Identity,
    ) -> Result<Self, std::io::Error> {
        Self::new_internal(addr, Some(identity), true, None).await
    }

    /// Internal constructor
    async fn new_internal(
        addr: &str,
        identity: Option<Identity>,
        strict_mode: bool,
        redirection: Option<RedirectionConfig>,
    ) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;

        let tls_acceptor = identity
            .map(|id| {
                let mut builder = native_tls::TlsAcceptor::builder(id);
                if strict_mode {
                    builder.accept_alpn(&[mssql_tds::core::TDS_8_ALPN_PROTOCOL]);
                } else {
                    // SQL Server's TDS 7.x PRELOGIN handshake supports TLS through 1.2:
                    // https://learn.microsoft.com/sql/relational-databases/security/networking/tds-8
                    builder.max_protocol_version(Some(native_tls::Protocol::Tlsv12));
                }
                builder.build().map(TlsAcceptor::from).map_err(|error| {
                    std::io::Error::other(format!("Failed to build TLS acceptor: {}", error))
                })
            })
            .transpose()?;

        let has_tls = tls_acceptor.is_some();
        if strict_mode {
            info!(
                "Mock TDS Server listening on {} with TDS 8.0 strict TLS mode (FedAuth + user/pass supported)",
                local_addr
            );
        } else if has_tls {
            info!(
                "Mock TDS Server listening on {} with TLS enabled (FedAuth + user/pass supported)",
                local_addr
            );
        } else {
            info!(
                "Mock TDS Server listening on {} (no TLS, FedAuth + user/pass supported)",
                local_addr
            );
        }

        if let Some(ref redir) = redirection {
            info!(
                "Redirection enabled: clients will be redirected to {}:{}",
                redir.redirect_host, redir.redirect_port
            );
        }

        Ok(Self {
            listener,
            local_addr,
            query_registry: Arc::new(Mutex::new(QueryRegistry::new())),
            tls_acceptor,
            strict_mode,
            connection_store: Arc::new(Mutex::new(ConnectionStore::new())),
            redirection,
            smp_config: SmpMockConfig::default(),
            connection_counter: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Configure server-side MARS / SMP negotiation and fault-injection options.
    pub fn with_smp_config(mut self, config: SmpMockConfig) -> Self {
        self.smp_config = config;
        self
    }

    /// Get a reference to the query registry for registering custom responses
    pub fn query_registry(&self) -> Arc<Mutex<QueryRegistry>> {
        Arc::clone(&self.query_registry)
    }

    /// Get a reference to the connection store for test verification.
    /// This allows tests to check connection state including received access tokens.
    pub fn connection_store(&self) -> Arc<Mutex<ConnectionStore>> {
        Arc::clone(&self.connection_store)
    }

    /// Get the local address the server is bound to
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Run the server (accepts connections in a loop)
    pub async fn run(self) -> Result<(), std::io::Error> {
        let listener = Arc::new(self.listener);
        let registry = self.query_registry;
        let tls_acceptor = self.tls_acceptor.map(Arc::new);
        let strict_mode = self.strict_mode;
        let connection_store = self.connection_store;
        let redirection = self.redirection.map(Arc::new);
        let smp_config = Arc::new(self.smp_config);
        let connection_counter = self.connection_counter;

        loop {
            let (socket, addr) = listener.accept().await?;
            info!("New connection from {}", addr);

            let conn_id = connection_counter.fetch_add(1, Ordering::SeqCst);
            let registry_clone = Arc::clone(&registry);
            let tls_acceptor_clone = tls_acceptor.clone();
            let store_clone = Arc::clone(&connection_store);
            let redirection_clone = redirection.clone();
            let smp_config_clone = Arc::clone(&smp_config);

            // Spawn a task to handle this connection
            tokio::spawn(async move {
                if let Err(e) = handle_connection_with_tls(
                    socket,
                    addr,
                    conn_id,
                    registry_clone,
                    tls_acceptor_clone,
                    strict_mode,
                    Arc::clone(&store_clone),
                    redirection_clone,
                    smp_config_clone,
                )
                .await
                {
                    error!("Error handling connection from {}: {}", addr, e);
                }
                store_clone.lock().await.closed_transports.insert(conn_id);
            });
        }
    }

    /// Run the server with a shutdown signal
    pub async fn run_with_shutdown(
        self,
        shutdown: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<(), std::io::Error> {
        let listener = Arc::new(Mutex::new(self.listener));
        let registry = self.query_registry;
        let tls_acceptor = self.tls_acceptor.map(Arc::new);
        let strict_mode = self.strict_mode;
        let connection_store = self.connection_store;
        let redirection = self.redirection.map(Arc::new);
        let smp_config = Arc::new(self.smp_config);
        let connection_counter = self.connection_counter;

        tokio::select! {
            result = async {
                loop {
                    let listener = listener.lock().await;
                    match listener.accept().await {
                        Ok((socket, addr)) => {
                            info!("New connection from {}", addr);
                            drop(listener); // Release lock before spawning

                            let conn_id = connection_counter.fetch_add(1, Ordering::SeqCst);
                            let registry_clone = Arc::clone(&registry);
                            let tls_acceptor_clone = tls_acceptor.clone();
                            let store_clone = Arc::clone(&connection_store);
                            let redirection_clone = redirection.clone();
                            let smp_config_clone = Arc::clone(&smp_config);

                            tokio::spawn(async move {
                                if let Err(e) = handle_connection_with_tls(
                                    socket,
                                    addr,
                                    conn_id,
                                    registry_clone,
                                    tls_acceptor_clone,
                                    strict_mode,
                                    Arc::clone(&store_clone),
                                    redirection_clone,
                                    smp_config_clone,
                                )
                                .await
                                {
                                    error!("Error handling connection from {}: {}", addr, e);
                                }
                                store_clone.lock().await.closed_transports.insert(conn_id);
                            });
                        }
                        Err(e) => {
                            error!("Error accepting connection: {}", e);
                            return Err(e);
                        }
                    }
                }
            } => result,
            _ = shutdown => {
                info!("Shutdown signal received, stopping server");
                Ok(())
            }
        }
    }
}

/// Handle a connection with optional TLS support.
/// FedAuth and username/password authentication are always supported.
#[allow(clippy::too_many_arguments)]
async fn handle_connection_with_tls(
    socket: TcpStream,
    addr: SocketAddr,
    conn_id: u64,
    query_registry: Arc<Mutex<QueryRegistry>>,
    tls_acceptor: Option<Arc<TlsAcceptor>>,
    strict_mode: bool,
    connection_store: Arc<Mutex<ConnectionStore>>,
    redirection: Option<Arc<RedirectionConfig>>,
    smp_config: Arc<SmpMockConfig>,
) -> Result<(), ProtocolError> {
    if strict_mode {
        // TDS 8.0 Strict mode: TLS handshake happens immediately on the socket
        // No TDS wrapping - raw TLS handshake followed by TDS packets over TLS
        let tls_acceptor = tls_acceptor.ok_or_else(|| {
            ProtocolError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Strict mode requires TLS acceptor",
            ))
        })?;

        debug!("Starting TDS 8.0 strict mode TLS handshake for {}", addr);

        let tls_stream = tls_acceptor.accept(socket).await.map_err(|e| {
            error!("TLS handshake failed in strict mode: {}", e);
            ProtocolError::Io(std::io::Error::other(format!(
                "TLS handshake failed: {}",
                e
            )))
        })?;

        info!("TLS handshake successful for {} (strict mode)", addr);
        handle_strict_encrypted_connection(
            tls_stream,
            addr,
            conn_id,
            query_registry,
            connection_store,
            redirection,
            smp_config,
        )
        .await
    } else {
        // TDS 7.4 mode: First handle PreLogin, then optionally do TDS-wrapped TLS
        let supports_tls = tls_acceptor.is_some();
        let (prelogin_socket, should_encrypt, mars_negotiated) =
            handle_prelogin_negotiation(socket, addr, supports_tls, &smp_config).await?;

        if should_encrypt && tls_acceptor.is_some() {
            // For TDS 7.4, the client wraps TLS handshake data in TDS PreLogin packets.
            // We need to use TdsTlsWrapper to unwrap TDS packets and extract TLS data.
            use crate::tds_tls_wrapper::TdsTlsWrapper;

            let tds_wrapper = TdsTlsWrapper::new(prelogin_socket);

            // Perform TLS handshake over the TDS-wrapped stream
            let tls_acceptor = tls_acceptor.ok_or_else(|| {
                ProtocolError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "TLS encryption was negotiated without a TLS acceptor",
                ))
            })?;
            let tls_stream = tls_acceptor.accept(tds_wrapper).await.map_err(|e| {
                error!("TLS handshake failed: {}", e);
                ProtocolError::Io(std::io::Error::other(format!(
                    "TLS handshake failed: {}",
                    e
                )))
            })?;

            info!("TLS handshake successful for {}", addr);
            handle_encrypted_tds_wrapped_connection(
                tls_stream,
                addr,
                conn_id,
                query_registry,
                connection_store,
                redirection,
                smp_config,
                mars_negotiated,
            )
            .await
        } else {
            // Continue without encryption
            handle_unencrypted_connection(
                prelogin_socket,
                addr,
                conn_id,
                query_registry,
                connection_store,
                redirection,
                smp_config,
                mars_negotiated,
            )
            .await
        }
    }
}

/// Upper bound for a reassembled client `PRELOGIN` body: `PL_OFFSET` and
/// `PL_OPTION_LENGTH` are big-endian `u16` (`MS-TDS 2.2.6.5`), so the farthest
/// reachable option byte is `u16::MAX + u16::MAX` (131,070 bytes).
const MAX_PRELOGIN_BODY_SIZE: usize = (u16::MAX as usize) + (u16::MAX as usize);

/// `MS-TDS 2.2.6.4`: a LOGIN7 "MUST NOT be longer than 128K-1 bytes". SQL Server
/// closes some shorter ones too (docs/protocols/spec-ambiguities.md).
const MAX_LOGIN7_SIZE: usize = 128 * 1024 - 1;

/// Validates a `PRELOGIN` packet header (`MS-TDS 2.2.3.1.2` / `2.2.6.5`),
/// returning `Ok(true)` on `EOM` (`0x01`), `Ok(false)` on a multi-packet
/// continuation (`0x00`), and `Err` for any other packet type or a defined
/// `IGNORE`/`RESETCONNECTION`/`RESETCONNECTIONSKIPTRAN` bit. Undefined status
/// bits "are not used and MUST be ignored".
fn validate_prelogin_header(header: &PacketHeader) -> Result<bool, ProtocolError> {
    if header.packet_type != PacketType::PreLogin {
        return Err(ProtocolError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Expected PreLogin, got {:?}", header.packet_type),
        )));
    }
    match header.status.bits() & 0x1B {
        0x00 => Ok(false),
        0x01 => Ok(true),
        bits => Err(ProtocolError::Protocol(format!(
            "PRELOGIN packet status must be 0x00 or 0x01, got 0x{bits:02x} (MS-TDS 2.2.3.1.2)"
        ))),
    }
}

/// Handle PreLogin packet to negotiate encryption and MARS.
/// Always advertises FedAuth support.
async fn handle_prelogin_negotiation(
    mut socket: TcpStream,
    addr: SocketAddr,
    supports_tls: bool,
    smp_config: &SmpMockConfig,
) -> Result<(TcpStream, bool, bool), ProtocolError> {
    // Read exact header + body bytes per packet (reassembling multi-packet
    // PRELOGIN up to EOM) so any coalesced follow-up packet (LOGIN7 or
    // TDS-wrapped TLS ClientHello) stays intact in `socket`.
    let mut prelogin_body = Vec::new();
    loop {
        let mut header_bytes = [0u8; PACKET_HEADER_SIZE];
        socket.read_exact(&mut header_bytes).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::UnexpectedEof {
                ProtocolError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "Connection closed during PreLogin",
                ))
            } else {
                ProtocolError::Io(err)
            }
        })?;
        let header = PacketHeader::parse(&mut &header_bytes[..])?;
        let is_eom = validate_prelogin_header(&header)?;
        let body_len = usize::from(header.length) - PACKET_HEADER_SIZE;
        if prelogin_body.len().saturating_add(body_len) > MAX_PRELOGIN_BODY_SIZE {
            return Err(ProtocolError::Protocol(format!(
                "PRELOGIN message exceeds {MAX_PRELOGIN_BODY_SIZE}-byte limit (MS-TDS 2.2.6.5)"
            )));
        }
        let start = prelogin_body.len();
        prelogin_body.resize(start + body_len, 0);
        socket
            .read_exact(&mut prelogin_body[start..])
            .await
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::UnexpectedEof {
                    ProtocolError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "Connection closed during PreLogin",
                    ))
                } else {
                    ProtocolError::Io(err)
                }
            })?;
        debug!("Received {} bytes from {} (PreLogin)", header.length, addr);
        if is_eom {
            break;
        }
    }

    let client_mars = parse_prelogin_mars_requested(&prelogin_body)?;
    let mars_negotiated = client_mars && smp_config.mars_supported;

    debug!(
        client_mars,
        mars_negotiated,
        major_version = smp_config.prelogin_major_version,
        "Handling PreLogin negotiation for {}",
        addr
    );

    // Build PreLogin response - always advertise FedAuth support
    let response = build_prelogin_response_full(
        supports_tls,
        true,
        mars_negotiated,
        smp_config.prelogin_major_version,
    );

    debug!("Sending {} bytes PreLogin response", response.len());
    socket.write_all(&response).await?;

    // Return socket, whether client should encrypt, and whether MARS was negotiated
    Ok((socket, supports_tls, mars_negotiated))
}

/// Replays bytes already buffered during the login phase ahead of `inner` so
/// coalesced post-LOGIN7 SMP frames (valid, partial, or malformed) are never lost.
struct PrefixedStream<S> {
    prefix: BytesMut,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if !self.prefix.is_empty() {
            let take = self.prefix.len().min(buf.remaining());
            let chunk = self.prefix.split_to(take);
            buf.put_slice(&chunk);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Tracks already-published telemetry vector lengths so each SMP frame publishes
/// only its incremental delta (`O(1)` amortized per frame instead of `O(N^2)`).
#[derive(Default)]
pub(crate) struct SmpPublishedCursor {
    fin_sids: usize,
    fins_on_active_requests: usize,
    opened_sids: usize,
    tds_packets: usize,
    syn_windows: usize,
    client_acks: usize,
    protocol_violations: usize,
    rpc_calls: usize,
    tm_requests_beside_pending: usize,
    tx_headers: usize,
    tm_requests: usize,
}

pub(crate) struct SmpTelemetryDelta {
    mars_negotiated: bool,
    smp_syn_count: u64,
    smp_fin_count: u64,
    reset_connection_count: u64,
    fin_sids: Vec<u16>,
    fins_on_active_requests: Vec<u16>,
    opened_sids: Vec<u16>,
    tds_packets: Vec<SmpTdsPacketRecord>,
    syn_windows: Vec<(u16, u32)>,
    client_acks: Vec<(u16, u32, u32)>,
    protocol_violations: Vec<String>,
    rpc_calls: Vec<(u16, RpcProcCall)>,
    tm_requests_beside_pending: Vec<u16>,
    tx_headers: Vec<(u64, u32)>,
    tm_requests: Vec<(u16, Option<u8>)>,
}

impl SmpPublishedCursor {
    fn from_initial(
        details: &SmpConnectionDetails,
        tx_headers: &[(u64, u32)],
        tm_requests: &[(u16, Option<u8>)],
    ) -> Self {
        Self {
            fin_sids: details.fin_sids.len(),
            fins_on_active_requests: details.fins_on_active_requests.len(),
            opened_sids: details.opened_sids.len(),
            tds_packets: details.tds_packets.len(),
            syn_windows: details.syn_windows.len(),
            client_acks: details.client_acks.len(),
            protocol_violations: details.protocol_violations.len(),
            rpc_calls: details.rpc_calls.len(),
            tm_requests_beside_pending: details.tm_requests_beside_pending.len(),
            tx_headers: tx_headers.len(),
            tm_requests: tm_requests.len(),
        }
    }

    fn reset_to(
        &mut self,
        details: &SmpConnectionDetails,
        tx_headers: &[(u64, u32)],
        tm_requests: &[(u16, Option<u8>)],
    ) {
        *self = Self::from_initial(details, tx_headers, tm_requests);
    }

    fn take_delta(
        &mut self,
        details: &SmpConnectionDetails,
        tx_headers: &[(u64, u32)],
        tm_requests: &[(u16, Option<u8>)],
    ) -> SmpTelemetryDelta {
        fn tail<T: Clone>(slice: &[T], cursor: &mut usize) -> Vec<T> {
            let start = (*cursor).min(slice.len());
            *cursor = slice.len();
            slice[start..].to_vec()
        }
        SmpTelemetryDelta {
            mars_negotiated: details.mars_negotiated,
            smp_syn_count: details.smp_syn_count,
            smp_fin_count: details.smp_fin_count,
            reset_connection_count: details.reset_connection_count,
            fin_sids: tail(&details.fin_sids, &mut self.fin_sids),
            fins_on_active_requests: tail(
                &details.fins_on_active_requests,
                &mut self.fins_on_active_requests,
            ),
            opened_sids: tail(&details.opened_sids, &mut self.opened_sids),
            tds_packets: tail(&details.tds_packets, &mut self.tds_packets),
            syn_windows: tail(&details.syn_windows, &mut self.syn_windows),
            client_acks: tail(&details.client_acks, &mut self.client_acks),
            protocol_violations: tail(&details.protocol_violations, &mut self.protocol_violations),
            rpc_calls: tail(&details.rpc_calls, &mut self.rpc_calls),
            tm_requests_beside_pending: tail(
                &details.tm_requests_beside_pending,
                &mut self.tm_requests_beside_pending,
            ),
            tx_headers: tail(tx_headers, &mut self.tx_headers),
            tm_requests: tail(tm_requests, &mut self.tm_requests),
        }
    }
}

struct StoreSmpPublisher<'a> {
    conn_id: u64,
    store: Arc<Mutex<ConnectionStore>>,
    seed: ConnectionSnapshotSeed<'a>,
    cursor: SmpPublishedCursor,
    last_publish: Option<SmpPublishKind>,
}

impl SmpTelemetryPublisher for StoreSmpPublisher<'_> {
    async fn publish(
        &mut self,
        details: &SmpConnectionDetails,
        tx_headers: &[(u64, u32)],
        tm_requests: &[(u16, Option<u8>)],
    ) {
        let mut store = self.store.lock().await;
        self.last_publish = Some(store.publish_smp_update(
            self.conn_id,
            &self.seed,
            &mut self.cursor,
            details,
            tx_headers,
            tm_requests,
        ));
    }
}

/// Switches a post-login connection into the server-side `[MC-SMP]` multiplexing loop.
async fn run_post_login_smp<S>(
    socket: S,
    mut processor: ConnectionProcessor,
    query_registry: Arc<Mutex<QueryRegistry>>,
    connection_store: Arc<Mutex<ConnectionStore>>,
) -> Result<(), ProtocolError>
where
    S: AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let conn_id = processor.conn_id();
    let config = processor.smp_config.clone();
    let buffered = std::mem::take(&mut processor.buffer);
    let stream = PrefixedStream {
        prefix: buffered,
        inner: socket,
    };
    let publisher = StoreSmpPublisher {
        conn_id,
        store: Arc::clone(&connection_store),
        seed: ConnectionSnapshotSeed {
            addr: processor.addr,
            received_token: processor.received_token.as_deref(),
            authenticated: processor.is_authenticated,
            user_agent: processor.user_agent.as_deref(),
            received_server_name: processor.received_server_name.as_deref(),
            received_database: processor.received_database.as_deref(),
            requested_feature_ids: &processor.requested_feature_ids,
            fedauth_workflow: processor.fedauth_workflow,
            login_details: &processor.login_details,
        },
        cursor: SmpPublishedCursor::from_initial(
            &processor.smp_details,
            &processor.transaction_descriptor_headers,
            &processor.transaction_manager_requests,
        ),
        last_publish: None,
    };
    let res = run_smp_connection_with_publisher(
        stream,
        query_registry,
        config,
        &mut processor.smp_details,
        &mut processor.transaction_descriptor_headers,
        &mut processor.transaction_manager_requests,
        publisher,
    )
    .await;
    connection_store.lock().await.store(&processor);
    res
}

/// Handle strict mode encrypted connection (TDS 8.0)
/// In strict mode, TLS is established first, then PreLogin and all other TDS packets
/// are exchanged over the encrypted channel.
/// Always supports FedAuth and username/password authentication.
async fn handle_strict_encrypted_connection(
    socket: TlsStream<TcpStream>,
    addr: SocketAddr,
    conn_id: u64,
    query_registry: Arc<Mutex<QueryRegistry>>,
    connection_store: Arc<Mutex<ConnectionStore>>,
    redirection: Option<Arc<RedirectionConfig>>,
    smp_config: Arc<SmpMockConfig>,
) -> Result<(), ProtocolError> {
    handle_strict_stream(
        socket,
        addr,
        conn_id,
        query_registry,
        connection_store,
        redirection,
        smp_config,
    )
    .await
}

/// Drains complete `PRELOGIN` packets from `buffer` into `prelogin_body`,
/// propagating malformed headers, unexpected packet types, or invalid status
/// bits, and returning `Ok(true)` once `EOM` completes the message.
fn take_prelogin_message(
    buffer: &mut BytesMut,
    prelogin_body: &mut Vec<u8>,
) -> Result<bool, ProtocolError> {
    while buffer.len() >= PACKET_HEADER_SIZE {
        let header = PacketHeader::parse(&mut &buffer[..])?;
        let is_eom = validate_prelogin_header(&header)?;
        let length = usize::from(header.length);
        if buffer.len() < length {
            return Ok(false);
        }
        let body_len = length - PACKET_HEADER_SIZE;
        if prelogin_body.len().saturating_add(body_len) > MAX_PRELOGIN_BODY_SIZE {
            return Err(ProtocolError::Protocol(format!(
                "PRELOGIN message exceeds {MAX_PRELOGIN_BODY_SIZE}-byte limit (MS-TDS 2.2.6.5)"
            )));
        }
        let pkt = buffer.split_to(length);
        prelogin_body.extend_from_slice(&pkt[PACKET_HEADER_SIZE..]);
        if is_eom {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn handle_strict_stream<S>(
    mut socket: S,
    addr: SocketAddr,
    conn_id: u64,
    query_registry: Arc<Mutex<QueryRegistry>>,
    connection_store: Arc<Mutex<ConnectionStore>>,
    redirection: Option<Arc<RedirectionConfig>>,
    smp_config: Arc<SmpMockConfig>,
) -> Result<(), ProtocolError>
where
    S: AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let redir_config = redirection.as_deref().cloned();
    let mut processor = ConnectionProcessor::new_with_config(
        conn_id,
        addr,
        Arc::clone(&query_registry),
        Some(Arc::clone(&connection_store)),
        redir_config,
        (*smp_config).clone(),
        false,
    );
    let mut prelogin_handled = false;
    let mut prelogin_body = Vec::new();

    loop {
        // Read data from TLS socket
        let n = socket.read_buf(processor.buffer_mut()).await?;

        if n == 0 {
            if !prelogin_handled {
                return Err(ProtocolError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "Connection closed during PreLogin",
                )));
            }
            debug!("TLS connection closed by client {} (strict mode)", addr);
            break;
        }

        debug!("Received {} encrypted bytes from {} (strict mode)", n, addr);

        // In strict mode, we need to handle PreLogin first, then other packets.
        // Fall through once PreLogin finishes so coalesced LOGIN7 bytes drain immediately.
        if !prelogin_handled {
            if !take_prelogin_message(processor.buffer_mut(), &mut prelogin_body)? {
                continue;
            }
            debug!("Handling PreLogin in strict mode");
            let client_mars =
                crate::protocol::parse_prelogin_mars_requested_for_mode(&prelogin_body, true)?;
            prelogin_body.clear();
            let mars_negotiated = client_mars && smp_config.mars_supported;
            processor.smp_details.mars_negotiated = mars_negotiated;

            // Send PreLogin response - strict mode already has encryption, always include FedAuth
            let response = build_prelogin_response_full(
                true,
                true,
                mars_negotiated,
                smp_config.prelogin_major_version,
            );
            debug!(
                "Sending {} bytes PreLogin response (strict mode)",
                response.len()
            );
            socket.write_all(&response).await?;
            prelogin_handled = true;
        }

        // Process other packets (Login7, SqlBatch, etc.)
        while let Some(response) = processor.process_packet(&mut socket).await? {
            debug!(
                "Sending {} encrypted bytes response (strict mode)",
                response.len()
            );
            socket.write_all(&response).await?;
            if processor.close_requested() {
                break;
            }
            if processor.should_enter_smp() {
                return run_post_login_smp(socket, processor, query_registry, connection_store)
                    .await;
            }
        }
        if processor.close_requested() {
            debug!("Closing connection {} after its closing query", addr);
            break;
        }
    }

    // Store connection info for test verification
    let mut store = connection_store.lock().await;
    store.store(&processor);

    Ok(())
}

/// Handle encrypted connection (after TLS handshake)
/// Always supports FedAuth and username/password authentication.
#[allow(dead_code)]
async fn handle_encrypted_connection(
    mut socket: TlsStream<TcpStream>,
    addr: SocketAddr,
    conn_id: u64,
    query_registry: Arc<Mutex<QueryRegistry>>,
    connection_store: Arc<Mutex<ConnectionStore>>,
) -> Result<(), ProtocolError> {
    let mut processor = ConnectionProcessor::new(
        conn_id,
        addr,
        query_registry,
        Some(Arc::clone(&connection_store)),
    );

    loop {
        // Read data from TLS socket
        let n = socket.read_buf(processor.buffer_mut()).await?;

        if n == 0 {
            debug!("TLS connection closed by client {}", addr);
            break;
        }

        debug!("Received {} encrypted bytes from {}", n, addr);

        // Process packets
        while let Some(response) = processor.process_packet(&mut socket).await? {
            debug!("Sending {} encrypted bytes response", response.len());
            socket.write_all(&response).await?;
            if processor.close_requested() {
                break;
            }
        }
        if processor.close_requested() {
            debug!("Closing connection {} after its closing query", addr);
            break;
        }
    }

    // Store connection info for test verification
    let mut store = connection_store.lock().await;
    store.store(&processor);

    Ok(())
}

/// Handle encrypted connection over TDS-wrapped TLS (TDS 7.4 style)
/// After the TLS handshake completes, subsequent TDS packets (Login7, SqlBatch, etc.)
/// are sent encrypted through TLS, but no longer wrapped in PreLogin packets.
/// Always supports FedAuth and username/password authentication.
#[allow(clippy::too_many_arguments)]
async fn handle_encrypted_tds_wrapped_connection(
    mut socket: TlsStream<crate::tds_tls_wrapper::TdsTlsWrapper>,
    addr: SocketAddr,
    conn_id: u64,
    query_registry: Arc<Mutex<QueryRegistry>>,
    connection_store: Arc<Mutex<ConnectionStore>>,
    redirection: Option<Arc<RedirectionConfig>>,
    smp_config: Arc<SmpMockConfig>,
    mars_negotiated: bool,
) -> Result<(), ProtocolError> {
    let redir_config = redirection.as_deref().cloned();
    let mut processor = ConnectionProcessor::new_with_config(
        conn_id,
        addr,
        Arc::clone(&query_registry),
        Some(Arc::clone(&connection_store)),
        redir_config,
        (*smp_config).clone(),
        mars_negotiated,
    );

    loop {
        // Read data from TLS socket (which wraps TdsTlsWrapper)
        let n = socket.read_buf(processor.buffer_mut()).await?;

        if n == 0 {
            debug!("TLS connection closed by client {}", addr);
            break;
        }

        debug!(
            "Received {} encrypted bytes from {} (TDS-wrapped TLS)",
            n, addr
        );

        // Process packets
        while let Some(response) = processor.process_packet(&mut socket).await? {
            debug!("Sending {} encrypted bytes response", response.len());
            socket.write_all(&response).await?;
            if processor.close_requested() {
                break;
            }
            if processor.should_enter_smp() {
                return run_post_login_smp(socket, processor, query_registry, connection_store)
                    .await;
            }
        }
        if processor.close_requested() {
            debug!("Closing connection {} after its closing query", addr);
            break;
        }
    }

    // Store connection info for test verification
    let mut store = connection_store.lock().await;
    store.store(&processor);

    Ok(())
}

/// Handle unencrypted connection (after PreLogin or no TLS)
/// Always supports FedAuth and username/password authentication.
#[allow(clippy::too_many_arguments)]
async fn handle_unencrypted_connection(
    mut socket: TcpStream,
    addr: SocketAddr,
    conn_id: u64,
    query_registry: Arc<Mutex<QueryRegistry>>,
    connection_store: Arc<Mutex<ConnectionStore>>,
    redirection: Option<Arc<RedirectionConfig>>,
    smp_config: Arc<SmpMockConfig>,
    mars_negotiated: bool,
) -> Result<(), ProtocolError> {
    let redir_config = redirection.as_deref().cloned();
    let mut processor = ConnectionProcessor::new_with_config(
        conn_id,
        addr,
        Arc::clone(&query_registry),
        Some(Arc::clone(&connection_store)),
        redir_config,
        (*smp_config).clone(),
        mars_negotiated,
    );

    loop {
        // Read data from plain socket
        let n = socket.read_buf(processor.buffer_mut()).await?;

        if n == 0 {
            debug!("Connection closed by client {}", addr);
            break;
        }

        debug!("Received {} bytes from {}", n, addr);

        // Process packets
        while let Some(response) = processor.process_packet(&mut socket).await? {
            debug!("Sending {} bytes response", response.len());
            socket.write_all(&response).await?;
            if processor.close_requested() {
                break;
            }
            if processor.should_enter_smp() {
                return run_post_login_smp(socket, processor, query_registry, connection_store)
                    .await;
            }
        }
        if processor.close_requested() {
            debug!("Closing connection {} after its closing query", addr);
            break;
        }
    }

    // Store connection info for test verification
    let mut store = connection_store.lock().await;
    store.store(&processor);

    Ok(())
}

/// Handle a single client connection (legacy, non-TLS)
#[allow(dead_code)]
async fn handle_connection(
    mut socket: TcpStream,
    addr: SocketAddr,
    query_registry: Arc<Mutex<QueryRegistry>>,
) -> Result<(), ProtocolError> {
    let mut buffer = BytesMut::with_capacity(4096);
    let mut prelogin_handled = false;
    let mut prelogin_body = Vec::new();
    let mut is_authenticated = false;

    loop {
        // Read data from socket
        let n = socket.read_buf(&mut buffer).await?;

        if n == 0 {
            if !prelogin_handled {
                return Err(ProtocolError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "Connection closed during PreLogin",
                )));
            }
            debug!("Connection closed by client {}", addr);
            break;
        }

        debug!("Received {} bytes from {}", n, addr);

        // Process all complete packets in the buffer
        while buffer.len() >= PACKET_HEADER_SIZE {
            // Parse packet header; propagate malformed headers to close the connection.
            let header = PacketHeader::parse(&mut &buffer[..])?;

            // Check if we have the full packet
            if buffer.len() < header.length as usize {
                debug!(
                    "Incomplete packet: have {} bytes, need {}",
                    buffer.len(),
                    header.length
                );
                break;
            }

            // Extract the complete packet
            let packet_data = buffer.split_to(header.length as usize);

            if !prelogin_handled && header.packet_type != PacketType::PreLogin {
                return Err(ProtocolError::Protocol(format!(
                    "Expected PreLogin before {:?} (MS-TDS 2.2.1.7 / 3.3.5.1)",
                    header.packet_type
                )));
            }

            // Process the packet
            let response = match header.packet_type {
                PacketType::PreLogin => {
                    if prelogin_handled {
                        return Err(ProtocolError::Protocol(
                            "Unexpected PreLogin packet after handshake".into(),
                        ));
                    }
                    let is_eom = validate_prelogin_header(&header)?;
                    let body = &packet_data[PACKET_HEADER_SIZE..];
                    if prelogin_body.len().saturating_add(body.len()) > MAX_PRELOGIN_BODY_SIZE {
                        return Err(ProtocolError::Protocol(format!(
                            "PRELOGIN message exceeds {MAX_PRELOGIN_BODY_SIZE}-byte limit \
                             (MS-TDS 2.2.6.5)"
                        )));
                    }
                    prelogin_body.extend_from_slice(body);
                    if !is_eom {
                        None
                    } else {
                        debug!("Handling PreLogin");
                        let _ = parse_prelogin_mars_requested(&prelogin_body)?;
                        prelogin_body.clear();
                        prelogin_handled = true;
                        Some(build_prelogin_response())
                    }
                }

                PacketType::Login7 => {
                    debug!("Handling Login7");
                    let packet_body = &packet_data[PACKET_HEADER_SIZE..];
                    let _auth_info = parse_login7_auth(packet_body);
                    is_authenticated = true;

                    // Build response with LoginAck + EnvChange + Done
                    let mut response = build_login_ack();
                    response.extend_from_slice(&build_done_token(0));

                    // Wrap in packet
                    let total_length = (PACKET_HEADER_SIZE + response.len()) as u16;
                    let mut packet = BytesMut::with_capacity(total_length as usize);
                    let resp_header = PacketHeader::new(PacketType::TabularResult, total_length, 1);
                    resp_header.write(&mut packet);
                    packet.extend_from_slice(&response);

                    Some(packet)
                }

                PacketType::SqlBatch => {
                    if !is_authenticated {
                        warn!("Received SQL batch before authentication");
                        Some(build_error_response("Not authenticated"))
                    } else {
                        debug!("Handling SQL batch");

                        // Extract packet body (skip header)
                        let packet_body = &packet_data[PACKET_HEADER_SIZE..];

                        // Parse SQL
                        match parse_sql_batch(packet_body) {
                            Ok(sql) => {
                                info!("Executing SQL: {}", sql);

                                // Look up query in registry
                                let registry = query_registry.lock().await;
                                if let Some(response) = registry.get(&sql) {
                                    Some(build_query_results(
                                        response,
                                        registry.data_classification(&sql),
                                        registry.following_result_sets(&sql),
                                        registry.trailing_info(&sql),
                                    ))
                                } else if sql.to_uppercase().starts_with("SELECT") {
                                    // Return empty result set with DONE for unknown SELECT queries
                                    let mut response = BytesMut::new();
                                    response.extend_from_slice(&build_done_token(0));

                                    let total_length = (PACKET_HEADER_SIZE + response.len()) as u16;
                                    let mut packet = BytesMut::with_capacity(total_length as usize);
                                    let resp_header = PacketHeader::new(
                                        PacketType::TabularResult,
                                        total_length,
                                        1,
                                    );
                                    resp_header.write(&mut packet);
                                    packet.extend_from_slice(&response);

                                    Some(packet)
                                } else {
                                    // For other commands, just return DONE
                                    let response = build_done_token(0);

                                    let total_length = (PACKET_HEADER_SIZE + response.len()) as u16;
                                    let mut packet = BytesMut::with_capacity(total_length as usize);
                                    let resp_header = PacketHeader::new(
                                        PacketType::TabularResult,
                                        total_length,
                                        1,
                                    );
                                    resp_header.write(&mut packet);
                                    packet.extend_from_slice(&response);

                                    Some(packet)
                                }
                            }
                            Err(e) => {
                                error!("Failed to parse SQL batch: {}", e);
                                Some(build_error_response("Failed to parse SQL"))
                            }
                        }
                    }
                }

                PacketType::RpcRequest => {
                    debug!("Handling RPC request (not fully implemented)");
                    // Just return DONE for now
                    let response = build_done_token(0);

                    let total_length = (PACKET_HEADER_SIZE + response.len()) as u16;
                    let mut packet = BytesMut::with_capacity(total_length as usize);
                    let resp_header = PacketHeader::new(PacketType::TabularResult, total_length, 1);
                    resp_header.write(&mut packet);
                    packet.extend_from_slice(&response);

                    Some(packet)
                }

                PacketType::TransactionManager => {
                    let packet_body = &packet_data[PACKET_HEADER_SIZE..];
                    let request_type = parse_transaction_manager_request(packet_body).unwrap_or(0);
                    debug!(
                        "Handling TransactionManager request (type {})",
                        request_type
                    );

                    let tokens = build_transaction_manager_response(request_type);

                    let total_length = (PACKET_HEADER_SIZE + tokens.len()) as u16;
                    let mut packet = BytesMut::with_capacity(total_length as usize);
                    let resp_header = PacketHeader::new(PacketType::TabularResult, total_length, 1);
                    resp_header.write(&mut packet);
                    packet.extend_from_slice(&tokens);

                    Some(packet)
                }

                other => {
                    warn!("Unhandled packet type: {:?}", other);
                    return Err(ProtocolError::Protocol(format!(
                        "Unhandled packet type {other:?}"
                    )));
                }
            };

            // Send response if we have one
            if let Some(response_data) = response {
                debug!("Sending {} bytes response", response_data.len());
                socket.write_all(&response_data).await?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_ack_reframes_responses_around_the_advertised_packet_limit() {
        use crate::protocol::test_oracle::message_payload;

        for size in [4089, 4090, 4091, 4096] {
            let body = vec![0xAD; size - PACKET_HEADER_SIZE];
            let original = packet(PacketType::TabularResult, 0x01, &body);
            let response = prepend_reset_connection_ack(BytesMut::from(original.as_slice()));

            debug_assert_packets_fit(&response);
            let payload = message_payload(&response);
            assert_eq!(payload.len(), body.len() + 6, "size {size}");
            assert_eq!(&payload[..6], &[0xE3, 3, 0, 0x12, 0, 0], "size {size}");
            assert_eq!(&payload[6..], body.as_slice(), "size {size}");
        }
    }

    #[tokio::test]
    async fn test_server_creation() {
        let server = MockTdsServer::new("127.0.0.1:0")
            .await
            .expect("mock server should bind to an ephemeral localhost port");
        let addr = server.local_addr();
        assert!(addr.port() > 0);
    }

    /// Without MARS too, a rollback resolves savepoint names as SQL Server 2025
    /// LocalDB answered (docs/protocols/spec-ambiguities.md, MS-TDS 2.2.6.9).
    #[tokio::test]
    async fn rollback_to_a_savepoint_keeps_the_transaction_without_mars() {
        use crate::protocol::test_oracle::{message_payload, token_names};
        use crate::protocol::{TM_BEGIN_XACT, TM_ROLLBACK_XACT, TM_SAVE_XACT};

        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
        processor.is_authenticated = true;
        let name = |text: &str, flags: &[u8]| {
            let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            [&[bytes.len() as u8][..], &bytes, flags].concat()
        };
        for (step, request_type, payload, expected) in [
            (
                "BEGIN",
                TM_BEGIN_XACT,
                vec![0, 0],
                &["ENVCHANGE 8", "DONE"][..],
            ),
            ("SAVE sp", TM_SAVE_XACT, name("sp", &[]), &["DONE"]),
            ("ROLLBACK sp", TM_ROLLBACK_XACT, name("sp", &[0]), &["DONE"]),
            (
                "ROLLBACK sp again",
                TM_ROLLBACK_XACT,
                name("sp", &[0]),
                &["ERROR 6401", "DONE"],
            ),
            (
                "ROLLBACK zz",
                TM_ROLLBACK_XACT,
                name("zz", &[0]),
                &["ERROR 6401", "DONE"],
            ),
            (
                "ROLLBACK",
                TM_ROLLBACK_XACT,
                name("", &[0]),
                &["ENVCHANGE 10", "DONE"],
            ),
        ] {
            let mut body = 4u32.to_le_bytes().to_vec();
            body.extend_from_slice(&request_type.to_le_bytes());
            body.extend_from_slice(&payload);
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::TransactionManager,
                0x01,
                &body,
            ));
            let reply = processor
                .process_packet(&mut tokio::io::empty())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(token_names(&message_payload(&reply)), expected, "{step}");
            // MS-TDS 2.2.7.6: Status, CurCmd 0xFD as SQL Server 2025 sends it, no rows.
            let status = if expected[0].starts_with("ERROR") {
                2
            } else {
                0
            };
            assert!(
                message_payload(&reply)
                    .ends_with(&[0xFD, status, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
                "{step}"
            );
        }
    }

    /// Like the SMP path, a transaction manager request whose RequestPayload
    /// breaks MS-TDS 2.2.6.9 closes the connection before it changes the
    /// transaction's names.
    #[tokio::test]
    async fn malformed_transaction_manager_payload_closes_without_mars() {
        use crate::protocol::test_oracle::{message_payload, token_names};
        use crate::protocol::{TM_BEGIN_XACT, TM_ROLLBACK_XACT, TM_SAVE_XACT};

        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
        processor.is_authenticated = true;
        // ALL_HEADERS with a Transaction Descriptor header (MS-TDS 2.2.5.3.2).
        let request = |request_type: u16, payload: &[u8]| {
            let mut body = 22u32.to_le_bytes().to_vec();
            body.extend_from_slice(&18u32.to_le_bytes());
            body.extend_from_slice(&2u16.to_le_bytes());
            body.extend_from_slice(&1u64.to_le_bytes());
            body.extend_from_slice(&1u32.to_le_bytes());
            body.extend_from_slice(&request_type.to_le_bytes());
            body.extend_from_slice(payload);
            packet(PacketType::TransactionManager, 0x01, &body)
        };
        let sp = [4, b's', 0, b'p', 0];
        let mut ask = async |bytes: Vec<u8>| {
            processor.buffer_mut().extend_from_slice(&bytes);
            processor.process_packet(&mut tokio::io::empty()).await
        };
        let begun = ask(request(TM_BEGIN_XACT, &[0, 0])).await.unwrap().unwrap();
        assert_eq!(
            token_names(&message_payload(&begun)),
            ["ENVCHANGE 8", "DONE"]
        );
        let trailing = ask(request(TM_SAVE_XACT, &[&sp[..], &[0xEE]].concat())).await;
        assert!(
            matches!(&trailing, Err(ProtocolError::Protocol(m)) if m.contains("2.2.6.9")),
            "{trailing:?}"
        );
        let back = ask(request(TM_ROLLBACK_XACT, &[&sp[..], &[0]].concat()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token_names(&message_payload(&back)), ["ERROR 6401", "DONE"]);
    }

    fn packet(packet_type: PacketType, status: u8, body: &[u8]) -> Vec<u8> {
        let length = u16::try_from(PACKET_HEADER_SIZE + body.len()).unwrap();
        let mut packet = vec![packet_type as u8, status];
        packet.extend_from_slice(&length.to_be_bytes());
        packet.extend_from_slice(&[0, 0, 1, 0]);
        packet.extend_from_slice(body);
        packet
    }

    /// An ALL_HEADERS section with no headers, then `sql` as UTF-16LE.
    fn batch_body(sql: &str) -> Vec<u8> {
        let mut body = 4u32.to_le_bytes().to_vec();
        body.extend(sql.encode_utf16().flat_map(u16::to_le_bytes));
        body
    }

    /// Minimal valid MS-TDS 2.2.6.5 PRELOGIN packet carrying the required first
    /// 6-byte VERSION token and TERMINATOR.
    const MINIMAL_PRELOGIN: [u8; 20] = [
        0x12, 0x01, 0x00, 0x14, 0, 0, 1, 0, 0x00, 0x00, 0x06, 0x00, 0x06, 0xFF, 16, 0, 0, 0, 0, 0,
    ];

    async fn read_tds_reply(client: &mut TcpStream) -> Vec<u8> {
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut hdr = [0; PACKET_HEADER_SIZE];
            client.read_exact(&mut hdr).await.unwrap();
            let len = usize::from(u16::from_be_bytes([hdr[2], hdr[3]]));
            let mut body = vec![0; len - PACKET_HEADER_SIZE];
            client.read_exact(&mut body).await.unwrap();
            body
        })
        .await
        .expect("timed out reading TDS reply")
    }

    /// The reply's first token type and, for a DONE, its status.
    async fn first_token_of_reply(
        processor: &mut ConnectionProcessor,
        packets: &[Vec<u8>],
    ) -> (u8, u16) {
        for packet in packets {
            processor.buffer_mut().extend_from_slice(packet);
        }
        let reply = processor
            .process_packet(&mut tokio::io::empty())
            .await
            .unwrap()
            .expect("a complete message is answered");
        assert!(processor.pending_batch.is_empty());
        let token = &reply[PACKET_HEADER_SIZE..];
        (token[0], u16::from_le_bytes([token[1], token[2]]))
    }

    #[tokio::test]
    async fn abandoned_partial_batch_does_not_prefix_the_next_batch() {
        const COLMETADATA: u8 = 0x81;
        const DONE: u8 = 0xFD;
        const DONE_ERROR: u16 = 0x0002;

        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        registry.lock().await.register(
            "SELECT 1",
            crate::query_response::QueryResponse::select_one(),
        );
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
        processor.is_authenticated = true;
        let select_one = packet(PacketType::SqlBatch, 0x01, &batch_body("SELECT 1"));

        // EOM | IGNORE withdraws the message: the server discards it rather
        // than running what was sent, and answers with DONE_ERROR (MS-TDS 2.2.1.7).
        let withdrawn = packet(PacketType::SqlBatch, 0x00, &batch_body("SELECT 1"));
        let ignore = packet(PacketType::SqlBatch, 0x03, &[]);
        assert_eq!(
            first_token_of_reply(&mut processor, &[withdrawn, ignore]).await,
            (DONE, DONE_ERROR)
        );
        assert_eq!(
            first_token_of_reply(&mut processor, std::slice::from_ref(&select_one))
                .await
                .0,
            COLMETADATA
        );

        // MS-TDS 2.2.1.7: sending ATTENTION (or any other packet type) mid-batch
        // without ending the batch with EOM | IGNORE is a protocol error and clears
        // the abandoned partial batch.
        let partial = packet(PacketType::SqlBatch, 0x00, &batch_body("SELECT 2 /*"));
        let attention = packet(PacketType::Attention, 0x01, &[]);
        processor.buffer_mut().extend_from_slice(&partial);
        processor.buffer_mut().extend_from_slice(&attention);
        assert!(matches!(
            processor.process_packet(&mut tokio::io::empty()).await,
            Err(ProtocolError::Protocol(_))
        ));
        assert!(processor.pending_batch.is_empty());
        assert_eq!(
            first_token_of_reply(&mut processor, &[select_one]).await.0,
            COLMETADATA
        );
    }

    #[tokio::test]
    async fn reset_connection_ack_toggle_controls_batch_acknowledgement() {
        const COLMETADATA: u8 = 0x81;
        const ENVCHANGE: u8 = 0xE3;
        const RESET_CONNECTION: u8 = 0x08;
        const RESET_CONNECTION_SKIP_TRAN: u8 = 0x10;

        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        registry.lock().await.register(
            "SELECT 1",
            crate::query_response::QueryResponse::select_one(),
        );
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry.clone(), None);
        processor.is_authenticated = true;
        let batch = |status| packet(PacketType::SqlBatch, 0x01 | status, &batch_body("SELECT 1"));
        async fn reply(processor: &mut ConnectionProcessor, packet: Vec<u8>) -> BytesMut {
            processor.buffer_mut().extend_from_slice(&packet);
            processor
                .process_packet(&mut tokio::io::empty())
                .await
                .unwrap()
                .unwrap()
        }

        // Enabled by default: a reset request is acknowledged before the reply.
        let default_acknowledged = reply(&mut processor, batch(RESET_CONNECTION)).await;
        assert_eq!(
            &default_acknowledged[PACKET_HEADER_SIZE..PACKET_HEADER_SIZE + 6],
            &[ENVCHANGE, 3, 0, 0x12, 0, 0]
        );

        // Disabled via toggle: a reset request gets the ordinary reply.
        registry.lock().await.set_reset_connection_ack(false);
        let plain = reply(&mut processor, batch(RESET_CONNECTION)).await;
        assert_eq!(plain[PACKET_HEADER_SIZE], COLMETADATA);
        assert_eq!(
            &default_acknowledged[PACKET_HEADER_SIZE + 6..],
            &plain[PACKET_HEADER_SIZE..]
        );

        // Re-enabled: both reset flags prepend ENVCHANGE type 18.
        registry.lock().await.set_reset_connection_ack(true);
        for status in [RESET_CONNECTION, RESET_CONNECTION_SKIP_TRAN] {
            let acknowledged = reply(&mut processor, batch(status)).await;
            assert_eq!(
                &acknowledged[PACKET_HEADER_SIZE..PACKET_HEADER_SIZE + 6],
                &[ENVCHANGE, 3, 0, 0x12, 0, 0]
            );
            assert_eq!(
                &acknowledged[PACKET_HEADER_SIZE + 6..],
                &plain[PACKET_HEADER_SIZE..]
            );
            assert_eq!(
                usize::from(u16::from_be_bytes([acknowledged[2], acknowledged[3]])),
                acknowledged.len()
            );
        }

        // Only reset-flagged requests are acknowledged.
        let unflagged = reply(&mut processor, batch(0)).await;
        assert_eq!(unflagged, plain);
    }

    #[tokio::test]
    async fn transaction_reset_ack_precedes_begin_including_delayed_completion() {
        use crate::protocol::{TM_BEGIN_XACT, build_transaction_manager_response_for};
        use crate::query_response::TM_BEGIN_COMPLETION_DELAY_KEY;

        const RESET_ACK: [u8; 6] = [0xE3, 3, 0, 0x12, 0, 0];
        let expected = build_transaction_manager_response_for(TM_BEGIN_XACT, false);
        for enabled in [false, true] {
            for reset_status in [0, 0x08, 0x10] {
                for delayed in [false, true] {
                    let mut registry = QueryRegistry::new();
                    registry.set_reset_connection_ack(enabled);
                    if delayed {
                        registry.register(
                            TM_BEGIN_COMPLETION_DELAY_KEY,
                            crate::query_response::QueryResponse::select_one()
                                .with_delay(Duration::from_millis(1)),
                        );
                    }
                    let mut processor = ConnectionProcessor::new(
                        0,
                        "127.0.0.1:1".parse().unwrap(),
                        Arc::new(Mutex::new(registry)),
                        None,
                    );
                    processor.is_authenticated = true;
                    let mut body = Vec::from(4u32.to_le_bytes());
                    body.extend_from_slice(&TM_BEGIN_XACT.to_le_bytes());
                    body.extend_from_slice(&[0, 0]); // ISOLATION_LEVEL, empty BEGIN_XACT_NAME
                    processor.buffer_mut().extend_from_slice(&packet(
                        PacketType::TransactionManager,
                        0x01 | reset_status,
                        &body,
                    ));
                    let (mut server, mut client) = tokio::io::duplex(1024);
                    let reply = processor
                        .process_packet(&mut server)
                        .await
                        .unwrap()
                        .unwrap();
                    drop(server);
                    let mut early = Vec::new();
                    client.read_to_end(&mut early).await.unwrap();
                    let first = if delayed { &early[..] } else { &reply[..] };
                    assert_eq!(
                        usize::from(u16::from_be_bytes([first[2], first[3]])),
                        first.len()
                    );
                    let mut tokens = first[PACKET_HEADER_SIZE..].to_vec();
                    if enabled && reset_status != 0 {
                        assert_eq!(&tokens[..RESET_ACK.len()], &RESET_ACK);
                        tokens.drain(..RESET_ACK.len());
                    }
                    if delayed {
                        assert_eq!(early[1], 0);
                        assert_eq!(early[6], 1);
                        assert_eq!(reply[1], 1);
                        assert_eq!(reply[6], 2);
                        assert_eq!(
                            usize::from(u16::from_be_bytes([reply[2], reply[3]])),
                            reply.len()
                        );
                        tokens.extend_from_slice(&reply[PACKET_HEADER_SIZE..]);
                    } else {
                        assert!(early.is_empty());
                    }
                    assert_eq!(tokens, expected);
                }
            }
        }
    }

    #[tokio::test]
    async fn invalid_packet_header_length_closes_connection_without_stalling() {
        use tokio::io::AsyncWriteExt;

        let bad_header = |packet_type: u8, length: u16| -> [u8; 8] {
            let [hi, lo] = length.to_be_bytes();
            [packet_type, 0x01, hi, lo, 0, 0, 1, 0]
        };

        // 1. Plain MockTdsServer: invalid header length both during PreLogin and
        //    after PreLogin (ConnectionProcessor::process_packet) closes the socket.
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        for length in [0u16, 7, 4097, u16::MAX] {
            // PreLogin phase.
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(&bad_header(0x12, length)).await.unwrap();
            let mut buf = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_millis(500), client.read(&mut buf))
                .await
                .unwrap_or_else(|_| panic!("plain PreLogin stalled on length {length}"))
                .unwrap();
            assert_eq!(n, 0, "plain PreLogin length {length} must close socket");

            // Post-PreLogin phase (process_packet).
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(&MINIMAL_PRELOGIN).await.unwrap();
            let mut resp_hdr = [0u8; PACKET_HEADER_SIZE];
            client.read_exact(&mut resp_hdr).await.unwrap();
            let resp_len = usize::from(u16::from_be_bytes([resp_hdr[2], resp_hdr[3]]));
            let mut resp_body = vec![0u8; resp_len - PACKET_HEADER_SIZE];
            client.read_exact(&mut resp_body).await.unwrap();

            client.write_all(&bad_header(0x10, length)).await.unwrap();
            let n = tokio::time::timeout(Duration::from_millis(500), client.read(&mut buf))
                .await
                .unwrap_or_else(|_| panic!("post-PreLogin stalled on length {length}"))
                .unwrap();
            assert_eq!(n, 0, "post-PreLogin length {length} must close socket");
        }

        shutdown_tx.send(()).unwrap();
        let _ = task.await;

        // 2. Strict-mode stream handler: invalid header length during PreLogin,
        //    unexpected packet type before PreLogin, and invalid header after PreLogin.
        let strict_cases: &[(&str, bool, [u8; 8])] = &[
            ("strict PreLogin length 7", false, bad_header(0x12, 7)),
            ("strict PreLogin length 4097", false, bad_header(0x12, 4097)),
            ("strict non-PreLogin first", false, bad_header(0x01, 8)),
            ("strict post-PreLogin length 7", true, bad_header(0x10, 7)),
            (
                "strict post-PreLogin length 4097",
                true,
                bad_header(0x10, 4097),
            ),
        ];
        for (case, do_prelogin, wire) in strict_cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(local).await.unwrap();
            let (server_sock, peer) = listener.accept().await.unwrap();
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let store = Arc::new(Mutex::new(ConnectionStore::new()));
            let handler = tokio::spawn(handle_strict_stream(
                server_sock,
                peer,
                0,
                registry,
                store,
                None,
                Arc::new(SmpMockConfig::default()),
            ));

            if *do_prelogin {
                client.write_all(&MINIMAL_PRELOGIN).await.unwrap();
                let mut resp_hdr = [0u8; PACKET_HEADER_SIZE];
                client.read_exact(&mut resp_hdr).await.unwrap();
                let resp_len = usize::from(u16::from_be_bytes([resp_hdr[2], resp_hdr[3]]));
                let mut resp_body = vec![0u8; resp_len - PACKET_HEADER_SIZE];
                client.read_exact(&mut resp_body).await.unwrap();
            }

            client.write_all(wire).await.unwrap();
            let mut buf = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_millis(500), client.read(&mut buf))
                .await
                .unwrap_or_else(|_| panic!("{case}: stalled instead of closing"))
                .unwrap();
            assert_eq!(n, 0, "{case}: must close socket");
            assert!(handler.await.unwrap().is_err(), "{case}: must return Err");
        }

        // 3. Mid-delay malformed header (try_take_attention) fails immediately.
        let mut registry = QueryRegistry::new();
        registry.register(
            "SELECT SLOW",
            crate::query_response::QueryResponse::select_one().with_delay(Duration::from_secs(10)),
        );
        let mut processor = ConnectionProcessor::new(
            0,
            "127.0.0.1:1".parse().unwrap(),
            Arc::new(Mutex::new(registry)),
            None,
        );
        processor.is_authenticated = true;
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::SqlBatch,
            0x01,
            &batch_body("SELECT SLOW"),
        ));
        let (mut server_io, mut client_io) = tokio::io::duplex(256);
        client_io.write_all(&bad_header(0x06, 4097)).await.unwrap();
        let res = tokio::time::timeout(
            Duration::from_millis(500),
            processor.process_packet(&mut server_io),
        )
        .await
        .expect("mid-delay invalid header must not wait out the 10s delay");
        assert!(matches!(res, Err(ProtocolError::Protocol(_))));

        // 4. Legacy handle_connection closes on invalid header length instead of stalling.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server_sock, peer) = listener.accept().await.unwrap();
        let legacy = tokio::spawn(handle_connection(
            server_sock,
            peer,
            Arc::new(Mutex::new(QueryRegistry::new())),
        ));
        client.write_all(&bad_header(0x12, 4097)).await.unwrap();
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_millis(500), client.read(&mut buf))
            .await
            .expect("legacy handle_connection stalled on length 4097")
            .unwrap();
        assert_eq!(n, 0);
        assert!(legacy.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn sql_batch_applies_env_changes_update_count_and_combinations() {
        use crate::protocol::TM_COMMIT_XACT;
        use crate::protocol::test_oracle::{message_payload, token_names};
        use crate::query_response::{InfoMessage, QueryResponse, TM_COMMIT_ERROR_KEY, TM_INFO_KEY};

        let mut registry = QueryRegistry::new();
        registry.set_database_change("USE appdb", "appdb");
        registry.set_language_change("USE appdb", "Ab");
        registry.close_connection_after("USE appdb");
        registry.register("SELECT 1", QueryResponse::select_one());
        registry.set_database_change("SELECT 1", "db");
        registry.set_update_count("UPDATE T SET A = 1", 7);
        registry.close_connection_after("UPDATE T SET A = 1");
        registry.register(
            "UPDATE SLOW",
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(10)),
        );
        registry.set_update_count("UPDATE SLOW", 2);
        registry.set_database_change("UPDATE SLOW", "db");
        registry.close_connection_after("UPDATE SLOW");
        registry.register(
            TM_COMMIT_ERROR_KEY,
            QueryResponse::new(Vec::new(), Vec::new()),
        );
        registry.register(
            TM_INFO_KEY,
            QueryResponse::new(Vec::new(), Vec::new())
                .with_info_tokens(vec![InfoMessage::new(50010, 10, "hi")]),
        );

        let mut processor = ConnectionProcessor::new(
            0,
            "127.0.0.1:1".parse().unwrap(),
            Arc::new(Mutex::new(registry)),
            None,
        );
        processor.is_authenticated = true;

        // 1. Unregistered batch with Database + Language ENVCHANGE (Database first).
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::SqlBatch,
            0x01,
            &batch_body("USE appdb"),
        ));
        let reply = processor
            .process_packet(&mut tokio::io::empty())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            message_payload(&reply),
            [
                0xE3, 0x0D, 0x00, 0x01, 0x05, b'a', 0, b'p', 0, b'p', 0, b'd', 0, b'b', 0, 0x00,
                0xE3, 0x07, 0x00, 0x02, 0x02, b'A', 0, b'b', 0, 0x00, 0xFD, 0x00, 0x00, 0xC1, 0x00,
                0, 0, 0, 0, 0, 0, 0, 0,
            ]
        );
        assert!(processor.close_requested());
        processor.close_after_response = false;

        // 2. Registered batch with Database ENVCHANGE + RESETCONNECTION (reset ack first).
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::SqlBatch,
            0x01 | 0x08,
            &batch_body("SELECT 1"),
        ));
        let reply = processor
            .process_packet(&mut tokio::io::empty())
            .await
            .unwrap()
            .unwrap();
        let payload = message_payload(&reply);
        assert_eq!(&payload[..6], &[0xE3, 3, 0, 0x12, 0, 0]);
        assert_eq!(
            &payload[6..16],
            &[0xE3, 0x07, 0x00, 0x01, 0x02, b'd', 0, b'b', 0, 0x00]
        );
        assert_eq!(payload[16], 0x81); // ColMetadata

        // 3. Update-count-only registration honors row count + close_connection_after.
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::SqlBatch,
            0x01,
            &batch_body("UPDATE T SET A = 1"),
        ));
        let reply = processor
            .process_packet(&mut tokio::io::empty())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            message_payload(&reply),
            [0xFD, 0x10, 0x00, 0xC5, 0x00, 7, 0, 0, 0, 0, 0, 0, 0]
        );
        assert!(processor.close_requested());
        processor.close_after_response = false;

        // 4. Update-count with registered delay honors the delay (interruptible by Attention).
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::SqlBatch,
            0x01,
            &batch_body("UPDATE SLOW"),
        ));
        let (mut server_io, mut client_io) = tokio::io::duplex(256);
        client_io
            .write_all(&packet(PacketType::Attention, 0x01, &[]))
            .await
            .unwrap();
        let reply = tokio::time::timeout(
            Duration::from_millis(500),
            processor.process_packet(&mut server_io),
        )
        .await
        .expect("delayed update count interrupted by Attention")
        .unwrap()
        .unwrap();
        assert_eq!(
            message_payload(&reply),
            [0xFD, 0x20, 0x00, 0xC1, 0x00, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        // 4b. Delayed update-count that elapses normally also emits ENVCHANGE + DONE_COUNT + close.
        registry_update_delay_check(&mut processor).await;

        // 5. TM_COMMIT_ERROR_KEY + TM_INFO_KEY + RESETCONNECTION combination,
        //    with fBeginXact and a restart name that must not be installed.
        let mut commit_body = Vec::from(4u32.to_le_bytes());
        commit_body.extend_from_slice(&TM_COMMIT_XACT.to_le_bytes());
        commit_body.extend_from_slice(&[0, 1, 0, 4, b'n', 0, b't', 0]);
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::TransactionManager,
            0x01 | 0x08,
            &commit_body,
        ));
        let reply = processor
            .process_packet(&mut tokio::io::empty())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            token_names(&message_payload(&reply)),
            ["ENVCHANGE 18", "INFO 50010", "ERROR 3902", "DONE"]
        );

        let mut rollback_nt = Vec::from(4u32.to_le_bytes());
        rollback_nt.extend_from_slice(&crate::protocol::TM_ROLLBACK_XACT.to_le_bytes());
        rollback_nt.extend_from_slice(&[4, b'n', 0, b't', 0, 0]);
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::TransactionManager,
            0x01,
            &rollback_nt,
        ));
        let reply = processor
            .process_packet(&mut tokio::io::empty())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            token_names(&message_payload(&reply)),
            ["INFO 50010", "ERROR 6401", "DONE"],
            "refused COMMIT with fBeginXact must not install restart name nt"
        );
    }

    async fn registry_update_delay_check(processor: &mut ConnectionProcessor) {
        use crate::protocol::test_oracle::message_payload;
        use crate::query_response::QueryResponse;

        {
            let mut reg = processor.query_registry.lock().await;
            reg.register(
                "UPDATE SHORT",
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_millis(5)),
            );
            reg.set_update_count("UPDATE SHORT", 2);
            reg.set_database_change("UPDATE SHORT", "db");
            reg.close_connection_after("UPDATE SHORT");
        }
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::SqlBatch,
            0x01,
            &batch_body("UPDATE SHORT"),
        ));
        let (mut server_io, _client_io) = tokio::io::duplex(256);
        let reply = processor
            .process_packet(&mut server_io)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            message_payload(&reply),
            [
                0xE3, 0x07, 0x00, 0x01, 0x02, b'd', 0, b'b', 0, 0x00, 0xFD, 0x10, 0x00, 0xC5, 0x00,
                2, 0, 0, 0, 0, 0, 0, 0,
            ]
        );
        assert!(processor.close_requested());
        processor.close_after_response = false;
    }

    #[tokio::test]
    async fn unsupported_and_unexpected_packet_types_close_connection_without_stalling() {
        use tokio::io::AsyncWriteExt;

        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        // 0x07 (BulkLoad, unsupported in this mock), 0x04 (server-only TabularResult),
        // and 0x12 (unexpected PreLogin after PreLogin completed) must all disconnect promptly.
        for (case, packet_type) in [
            ("BulkLoad 0x07", 0x07u8),
            ("TabularResult 0x04", 0x04u8),
            ("post-handshake PreLogin 0x12", 0x12u8),
        ] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(&MINIMAL_PRELOGIN).await.unwrap();
            let mut resp_hdr = [0u8; PACKET_HEADER_SIZE];
            client.read_exact(&mut resp_hdr).await.unwrap();
            let resp_len = usize::from(u16::from_be_bytes([resp_hdr[2], resp_hdr[3]]));
            let mut resp_body = vec![0u8; resp_len - PACKET_HEADER_SIZE];
            client.read_exact(&mut resp_body).await.unwrap();

            client
                .write_all(&[packet_type, 0x01, 0x00, 0x08, 0, 0, 1, 0])
                .await
                .unwrap();
            let mut buf = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_millis(500), client.read(&mut buf))
                .await
                .unwrap_or_else(|_| panic!("{case} stalled instead of closing socket"))
                .unwrap();
            assert_eq!(n, 0, "{case} must close socket");
        }

        shutdown_tx.send(()).unwrap();
        let _ = task.await;
    }

    #[tokio::test]
    async fn delayed_begin_attention_continues_response_packet_sequence() {
        use crate::protocol::TM_BEGIN_XACT;
        use crate::protocol::test_oracle::{message_payload, token_names};
        use crate::query_response::{
            InfoMessage, QueryResponse, TM_BEGIN_COMPLETION_DELAY_KEY, TM_INFO_KEY,
        };
        use tokio::io::AsyncWriteExt;

        for (case, extra_info, expected_ack_id) in [
            ("single early packet", false, 2u8),
            ("multi-packet early prefix", true, 3u8),
        ] {
            let mut registry = QueryRegistry::new();
            registry.register(
                TM_BEGIN_COMPLETION_DELAY_KEY,
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(10)),
            );
            if extra_info {
                // >4,088 bytes of INFO tokens force `begun` across 2 packets (IDs 1 and 2).
                let big_msg = "i".repeat(2_200);
                registry.register(
                    TM_INFO_KEY,
                    QueryResponse::new(Vec::new(), Vec::new())
                        .with_info_tokens(vec![InfoMessage::new(50010, 10, big_msg)]),
                );
            }
            let mut processor = ConnectionProcessor::new(
                0,
                "127.0.0.1:1".parse().unwrap(),
                Arc::new(Mutex::new(registry)),
                None,
            );
            processor.is_authenticated = true;

            let mut body = Vec::from(4u32.to_le_bytes());
            body.extend_from_slice(&TM_BEGIN_XACT.to_le_bytes());
            body.extend_from_slice(&[0, 0]); // ISOLATION_LEVEL, empty BEGIN_XACT_NAME
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::TransactionManager,
                0x01 | 0x08, // EOM | RESETCONNECTION
                &body,
            ));

            let (mut server_io, mut client_io) = tokio::io::duplex(16_384);
            let client_task = tokio::spawn(async move {
                let mut early = Vec::new();
                // Read until the first non-EOM packet(s) arrive, then send Attention.
                let mut tmp = [0u8; 4096];
                let expected_early_packets = usize::from(expected_ack_id - 1);
                let mut seen_packets = 0usize;
                let mut offset = 0usize;
                while seen_packets < expected_early_packets {
                    let n = client_io.read(&mut tmp).await.unwrap();
                    assert!(n > 0);
                    early.extend_from_slice(&tmp[..n]);
                    while early.len() >= offset + PACKET_HEADER_SIZE {
                        let len =
                            usize::from(u16::from_be_bytes([early[offset + 2], early[offset + 3]]));
                        if early.len() < offset + len {
                            break;
                        }
                        assert_eq!(early[offset + 1] & 0x01, 0, "{case}: early packet EOM");
                        offset += len;
                        seen_packets += 1;
                    }
                }
                client_io
                    .write_all(&packet(PacketType::Attention, 0x01, &[]))
                    .await
                    .unwrap();
                early
            });

            let reply = tokio::time::timeout(
                Duration::from_secs(2),
                processor.process_packet(&mut server_io),
            )
            .await
            .unwrap_or_else(|_| panic!("{case}: Attention did not interrupt delayed BEGIN"))
            .unwrap()
            .unwrap();
            drop(server_io);
            let early = client_task.await.unwrap();

            assert_eq!(reply[6], expected_ack_id, "{case}: DONE_ATTN packet ID");
            assert_eq!(reply[1] & 0x01, 0x01, "{case}: DONE_ATTN must carry EOM");

            // Full wire sequence passes the independent MS-TDS 2.2.3.1 packet-ID oracle.
            let combined = [&early[..], &reply[..]].concat();
            let payload = message_payload(&combined);
            let expected_tokens: &[&str] = if extra_info {
                &["ENVCHANGE 18", "INFO 50010", "ENVCHANGE 8", "DONE"]
            } else {
                &["ENVCHANGE 18", "ENVCHANGE 8", "DONE"]
            };
            assert_eq!(token_names(&payload), expected_tokens, "{case}");
            assert_eq!(
                u16::from_le_bytes([payload[payload.len() - 12], payload[payload.len() - 11]]),
                0x0020,
                "{case}: final DONE carries DONE_ATTN"
            );
        }
    }

    /// Cancelling a reset-carrying request during its initial delay still leads
    /// `DONE_ATTN` with `ENVCHANGE` type 18 across SQL batch, registered RPC,
    /// unmatched (`RPC_DELAY_KEY`) RPC, and transaction-manager delays, and
    /// respects `set_reset_connection_ack(false)`.
    #[tokio::test]
    async fn cancelled_reset_requests_acknowledge_reset_across_all_delayed_paths() {
        use crate::protocol::TM_BEGIN_XACT;
        use crate::protocol::test_oracle::{message_payload, token_names};
        use crate::query_response::{QueryResponse, RPC_DELAY_KEY, TM_BEGIN_DELAY_KEY};
        use tokio::io::AsyncWriteExt;

        let mut registry = QueryRegistry::new();
        registry.register(
            "SELECT SLOW",
            QueryResponse::select_one().with_delay(Duration::from_secs(10)),
        );
        registry.close_connection_after("SELECT SLOW");
        registry.register(
            "RPC SLOW",
            QueryResponse::select_one().with_delay(Duration::from_secs(10)),
        );
        registry.register(
            RPC_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(10)),
        );
        registry.register(
            TM_BEGIN_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(10)),
        );
        let registry = Arc::new(Mutex::new(registry));
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry.clone(), None);
        processor.is_authenticated = true;

        // Spec-framed ALL_HEADERS carrying an autocommit TransactionDescriptor (MS-TDS 2.2.5.3.2).
        let autocommit_all_headers = || -> Vec<u8> {
            let mut h = 22u32.to_le_bytes().to_vec();
            h.extend_from_slice(&18u32.to_le_bytes());
            h.extend_from_slice(&2u16.to_le_bytes());
            h.extend_from_slice(&0u64.to_le_bytes());
            h.extend_from_slice(&1u32.to_le_bytes());
            h
        };
        // Spec-framed sp_executesql (ProcID 10) carrying `@stmt` as NVARCHAR (MS-TDS 2.2.6.6).
        let rpc_executesql = |sql: &str| -> Vec<u8> {
            let mut body = autocommit_all_headers();
            body.extend_from_slice(&[0xFF, 0xFF, 10, 0, 0, 0]);
            let utf16: Vec<u8> = sql.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let byte_len = u16::try_from(utf16.len()).unwrap();
            body.push(0); // unnamed param
            body.push(0); // StatusFlags
            body.push(0xE7); // NVARCHARTYPE
            body.extend_from_slice(&byte_len.to_le_bytes());
            body.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]); // collation
            body.extend_from_slice(&byte_len.to_le_bytes());
            body.extend_from_slice(&utf16);
            body
        };
        // Spec-framed named procedure with no parameters (MS-TDS 2.2.6.6).
        let rpc_named = |name: &str| -> Vec<u8> {
            let mut body = autocommit_all_headers();
            let utf16: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let chars = u16::try_from(utf16.len() / 2).unwrap();
            body.extend_from_slice(&chars.to_le_bytes());
            body.extend_from_slice(&utf16);
            body.extend_from_slice(&[0, 0]); // OptionFlags
            body
        };
        let mut begin_body = Vec::from(4u32.to_le_bytes());
        begin_body.extend_from_slice(&TM_BEGIN_XACT.to_le_bytes());
        begin_body.extend_from_slice(&[0, 0]); // ISOLATION_LEVEL, empty BEGIN_XACT_NAME

        let cases = [
            (
                "delayed SqlBatch + RESETCONNECTION",
                PacketType::SqlBatch,
                0x08u8,
                batch_body("SELECT SLOW"),
            ),
            (
                "delayed registered RPC + RESETCONNECTIONSKIPTRAN",
                PacketType::RpcRequest,
                0x10u8,
                rpc_executesql("RPC SLOW"),
            ),
            (
                "delayed unmatched RPC (RPC_DELAY_KEY) + RESETCONNECTION",
                PacketType::RpcRequest,
                0x08u8,
                rpc_named("sp_datatype_info"),
            ),
            (
                "delayed TransactionManager BEGIN + RESETCONNECTION",
                PacketType::TransactionManager,
                0x08u8,
                begin_body,
            ),
        ];

        for (case, pkt_type, reset_bit, body) in cases {
            processor
                .buffer_mut()
                .extend_from_slice(&packet(pkt_type, 0x01 | reset_bit, &body));
            let (mut server_io, mut client_io) = tokio::io::duplex(256);
            client_io
                .write_all(&packet(PacketType::Attention, 0x01, &[]))
                .await
                .unwrap();
            let reply = tokio::time::timeout(
                Duration::from_secs(2),
                processor.process_packet(&mut server_io),
            )
            .await
            .unwrap_or_else(|_| panic!("{case}: Attention timed out"))
            .unwrap()
            .unwrap();
            let payload = message_payload(&reply);
            assert_eq!(token_names(&payload), ["ENVCHANGE 18", "DONE"], "{case}");
            assert_eq!(
                u16::from_le_bytes([payload[payload.len() - 12], payload[payload.len() - 11]]),
                0x0020,
                "{case}: DONE_ATTN"
            );
            assert!(
                !processor.close_requested(),
                "{case}: cancelled query must not close"
            );
        }

        // With reset ack disabled, a cancelled reset request gets only DONE_ATTN.
        registry.lock().await.set_reset_connection_ack(false);
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::SqlBatch,
            0x01 | 0x08,
            &batch_body("SELECT SLOW"),
        ));
        let (mut server_io, mut client_io) = tokio::io::duplex(256);
        client_io
            .write_all(&packet(PacketType::Attention, 0x01, &[]))
            .await
            .unwrap();
        let reply = processor
            .process_packet(&mut server_io)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token_names(&message_payload(&reply)), ["DONE"]);
    }

    #[tokio::test]
    async fn coalesced_closing_batch_does_not_answer_following_packet() {
        use tokio::io::AsyncWriteExt;

        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let registry = server.query_registry();
        {
            let mut reg = registry.lock().await;
            reg.register(
                "SELECT CLOSE_NOW",
                crate::query_response::QueryResponse::select_one(),
            );
            reg.close_connection_after("SELECT CLOSE_NOW");
            reg.register(
                "SELECT AFTER_CLOSE",
                crate::query_response::QueryResponse::select_one(),
            );
        }
        let addr = server.local_addr();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        let mut client = TcpStream::connect(addr).await.unwrap();
        // PreLogin
        client.write_all(&MINIMAL_PRELOGIN).await.unwrap();
        let mut hdr = [0u8; PACKET_HEADER_SIZE];
        client.read_exact(&mut hdr).await.unwrap();
        let len = usize::from(u16::from_be_bytes([hdr[2], hdr[3]]));
        client
            .read_exact(&mut vec![0u8; len - PACKET_HEADER_SIZE])
            .await
            .unwrap();

        // Login7 (minimal 94-byte body)
        let login = packet(PacketType::Login7, 0x01, &[0u8; 94]);
        client.write_all(&login).await.unwrap();
        client.read_exact(&mut hdr).await.unwrap();
        let len = usize::from(u16::from_be_bytes([hdr[2], hdr[3]]));
        client
            .read_exact(&mut vec![0u8; len - PACKET_HEADER_SIZE])
            .await
            .unwrap();

        // Send closing batch and follow-up batch in ONE write so both land in one read_buf.
        let both = [
            packet(PacketType::SqlBatch, 0x01, &batch_body("SELECT CLOSE_NOW")),
            packet(
                PacketType::SqlBatch,
                0x01,
                &batch_body("SELECT AFTER_CLOSE"),
            ),
        ]
        .concat();
        client.write_all(&both).await.unwrap();

        // Read the closing batch's response.
        client.read_exact(&mut hdr).await.unwrap();
        let len = usize::from(u16::from_be_bytes([hdr[2], hdr[3]]));
        let mut body = vec![0u8; len - PACKET_HEADER_SIZE];
        client.read_exact(&mut body).await.unwrap();
        assert_eq!(body[0], 0x81);

        // Next read must be immediate EOF — the coalesced follow-up batch must not be answered.
        let mut extra = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_millis(500), client.read(&mut extra))
            .await
            .expect("server must close immediately after closing batch")
            .unwrap();
        assert_eq!(n, 0, "coalesced follow-up batch must not be answered");

        shutdown_tx.send(()).unwrap();
        let _ = task.await;
    }

    /// A login response that outgrows one packet, here through a long JSON
    /// FEATUREEXTACK payload, is framed into packets that fit.
    #[tokio::test]
    async fn login_response_with_a_long_feature_ack_spans_packets() {
        use crate::protocol::test_oracle::message_payload;

        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        registry.lock().await.set_json_ack(Some(vec![0x01; 5000]));
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
        processor.requested_feature_ids = vec![FEATURE_EXT_JSON];

        let payload = message_payload(&processor.login_response_packet(false).await);
        let done = &payload[payload.len() - build_done_token(0).len()..];
        assert!(
            payload.len() > 5000 && done[0] == 0xFD,
            "{} bytes",
            payload.len()
        );
    }

    #[tokio::test]
    async fn login_response_combines_smp_version_and_login_collation() {
        use crate::protocol::test_oracle::message_payload;

        const CUSTOM_TDS_VERSION: u32 = 0x730B0003; // TDS 7.3B (MS-TDS 2.2.7.14)
        const CUSTOM_MAJOR_VERSION: u8 = 15;
        const CUSTOM_COLLATION: [u8; 5] = [0x09, 0x04, 0xC0, 0x00, 0x33];

        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        registry.lock().await.set_login_collation(CUSTOM_COLLATION);
        let smp_config = SmpMockConfig {
            login_ack_tds_version: CUSTOM_TDS_VERSION,
            prelogin_major_version: CUSTOM_MAJOR_VERSION,
            ..SmpMockConfig::default()
        };
        let processor = ConnectionProcessor::new_with_config(
            0,
            "127.0.0.1:1".parse().unwrap(),
            registry,
            None,
            None,
            smp_config,
            false,
        );

        let payload = message_payload(&processor.login_response_packet(false).await);
        // LOGINACK (0xAD): len = 36 ("MockTdsServer" UTF-16LE = 26 bytes + 10 fixed bytes).
        assert_eq!(payload[0], 0xAD);
        assert_eq!(&payload[1..3], &36u16.to_le_bytes());
        assert_eq!(&payload[4..8], &CUSTOM_TDS_VERSION.to_be_bytes());
        assert_eq!(payload[35], CUSTOM_MAJOR_VERSION);
        // SQL_COLLATION ENVCHANGE (0xE3, type 7) immediately follows LOGINACK at offset 39.
        assert_eq!(
            &payload[39..50],
            &[0xE3, 8, 0, 7, 5, 0x09, 0x04, 0xC0, 0x00, 0x33, 0]
        );
    }

    /// An update count keeps the delay and `close_connection_after` registered
    /// for its batch; only the result set gives way to a DONE_COUNT.
    #[tokio::test]
    async fn an_update_count_keeps_its_batchs_delay_and_close() {
        use crate::protocol::test_oracle::message_payload;
        use crate::query_response::QueryResponse;

        const UPDATE: &str = "UPDATE T SET A = 1";
        // DONE with DONE_COUNT, CurCmd 0xC5 (UPDATE) and DoneRowCount 2 (MS-TDS 2.2.7.6).
        const DONE_COUNT_2: [u8; 13] = [0xFD, 0x10, 0x00, 0xC5, 0x00, 2, 0, 0, 0, 0, 0, 0, 0];
        let delay = Duration::from_millis(200);
        for (delayed, closes) in [(false, false), (true, false), (false, true), (true, true)] {
            let case = format!("delayed {delayed}, closes {closes}");
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            {
                let mut registry = registry.lock().await;
                let response = QueryResponse::new(Vec::new(), Vec::new());
                registry.register(
                    UPDATE,
                    if delayed {
                        response.with_delay(delay)
                    } else {
                        response
                    },
                );
                registry.set_update_count(UPDATE, 2);
                if closes {
                    registry.close_connection_after(UPDATE);
                }
            }
            let mut processor =
                ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
            processor.is_authenticated = true;
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::SqlBatch,
                0x01,
                &batch_body(UPDATE),
            ));
            let (_client, mut socket) = tokio::io::duplex(1024);
            let sent = tokio::time::Instant::now();
            let response = processor
                .process_packet(&mut socket)
                .await
                .unwrap()
                .unwrap();
            let waited = sent.elapsed();

            assert_eq!(message_payload(&response), DONE_COUNT_2, "{case}");
            assert!(
                !delayed || waited >= delay,
                "{case}: answered after {waited:?}"
            );
            assert_eq!(processor.close_requested(), closes, "{case}");
        }
    }

    /// A batch sent while the response to the previous one is still delayed
    /// waits for that response, as MS-TDS 3.3.5.9 asks of a server.
    #[tokio::test]
    async fn a_batch_sent_during_a_delayed_response_waits_for_it() {
        use crate::protocol::test_oracle::message_payload;
        use crate::query_response::QueryResponse;

        const FIRST: &str = "UPDATE T SET A = 1";
        const SECOND: &str = "UPDATE T SET A = 2";
        // DONE with DONE_COUNT, CurCmd 0xC5 (UPDATE) and DoneRowCount (MS-TDS 2.2.7.6).
        let done_count = |rows: u8| vec![0xFD, 0x10, 0x00, 0xC5, 0x00, rows, 0, 0, 0, 0, 0, 0, 0];
        let delay = Duration::from_millis(200);
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        {
            let mut registry = registry.lock().await;
            registry.register(
                FIRST,
                QueryResponse::new(Vec::new(), Vec::new()).with_delay(delay),
            );
            registry.set_update_count(FIRST, 1);
            registry.set_update_count(SECOND, 2);
        }
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
        processor.is_authenticated = true;
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::SqlBatch,
            0x01,
            &batch_body(FIRST),
        ));
        let (mut client, mut socket) = tokio::io::duplex(1024);
        client
            .write_all(&packet(PacketType::SqlBatch, 0x01, &batch_body(SECOND)))
            .await
            .unwrap();

        let sent = tokio::time::Instant::now();
        let first = processor
            .process_packet(&mut socket)
            .await
            .unwrap()
            .unwrap();
        let waited = sent.elapsed();
        let second = processor
            .process_packet(&mut socket)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            [message_payload(&first), message_payload(&second)],
            [done_count(1), done_count(2)]
        );
        assert!(waited >= delay, "answered after {waited:?}");
    }

    /// An ATTENTION that reached the mock in the same read as its request
    /// cancels the request's delayed response at once (MS-TDS 3.3.5.9).
    #[tokio::test]
    async fn an_attention_read_with_its_request_cancels_the_delay() {
        use crate::protocol::test_oracle::message_payload;
        use crate::query_response::QueryResponse;

        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        registry.lock().await.register(
            "SELECT 1",
            QueryResponse::select_one().with_delay(Duration::from_secs(30)),
        );
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
        processor.is_authenticated = true;
        processor.buffer_mut().extend_from_slice(&packet(
            PacketType::SqlBatch,
            0x01,
            &batch_body("SELECT 1"),
        ));
        processor
            .buffer_mut()
            .extend_from_slice(&packet(PacketType::Attention, 0x01, &[]));
        let (_client, mut socket) = tokio::io::duplex(1024);

        let ack = tokio::time::timeout(
            Duration::from_secs(5),
            processor.process_packet(&mut socket),
        )
        .await
        .expect("the ATTENTION ends the delay")
        .unwrap()
        .unwrap();
        let done = message_payload(&ack);
        assert_eq!(
            (done.len(), done[0], u16::from_le_bytes([done[1], done[2]])),
            (13, 0xFD, 0x0020)
        );
    }

    /// On non-SMP connections, applied `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN`
    /// clears prepared plans (keeping subsequent handle IDs monotonic) even when
    /// `SmpMockConfig::omit_reset_connection_ack` suppresses ENVCHANGE type 18,
    /// while `IGNORE`-withdrawn single- and multi-packet reset requests preserve
    /// prepared plans and emit no reset acknowledgement.
    #[tokio::test]
    async fn non_smp_reset_clears_prepared_plans_after_ignore_withdrawal() {
        use crate::prepared::{SP_EXECUTE, SP_PREPEXEC};
        use crate::protocol::test_oracle::{message_payload, token_names};

        let all_headers = || -> Vec<u8> {
            let mut h = 22u32.to_le_bytes().to_vec();
            h.extend_from_slice(&18u32.to_le_bytes());
            h.extend_from_slice(&2u16.to_le_bytes());
            h.extend_from_slice(&0u64.to_le_bytes());
            h.extend_from_slice(&1u32.to_le_bytes());
            h
        };
        let push_int_param = |body: &mut Vec<u8>, value: Option<i32>, by_ref: bool| {
            body.push(0); // unnamed
            body.push(if by_ref { 0x01 } else { 0x00 });
            body.push(0x26); // INTN
            body.push(4);
            match value {
                Some(v) => {
                    body.push(4);
                    body.extend_from_slice(&v.to_le_bytes());
                }
                None => body.push(0),
            }
        };
        let push_nvarchar_param = |body: &mut Vec<u8>, text: &str| {
            let utf16: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let byte_len = u16::try_from(utf16.len()).unwrap();
            body.push(0); // unnamed
            body.push(0);
            body.push(0xE7); // NVARCHARTYPE
            body.extend_from_slice(&byte_len.to_le_bytes());
            body.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]);
            body.extend_from_slice(&byte_len.to_le_bytes());
            body.extend_from_slice(&utf16);
        };
        let prepexec_body = |sql: &str| -> Vec<u8> {
            let mut body = all_headers();
            body.extend_from_slice(&0xFFFFu16.to_le_bytes());
            body.extend_from_slice(&SP_PREPEXEC.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            push_int_param(&mut body, None, true);
            push_nvarchar_param(&mut body, "");
            push_nvarchar_param(&mut body, sql);
            body
        };
        let execute_body = |handle: i32| -> Vec<u8> {
            let mut body = all_headers();
            body.extend_from_slice(&0xFFFFu16.to_le_bytes());
            body.extend_from_slice(&SP_EXECUTE.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            push_int_param(&mut body, Some(handle), false);
            body
        };
        let returned_handle = |payload: &[u8]| -> i32 {
            // RETURNVALUE (0xAC) ends with INTN(0x26, 4) + len(4) + i32 LE right before DONEPROC.
            let doneproc_pos = payload.len() - 13;
            i32::from_le_bytes(
                payload[doneproc_pos - 4..doneproc_pos]
                    .try_into()
                    .expect("4-byte handle"),
            )
        };

        for (omit_ack, reset_bit) in [(false, 0x08u8), (true, 0x10u8)] {
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let mut processor = ConnectionProcessor::new_with_config(
                0,
                "127.0.0.1:1".parse().unwrap(),
                registry,
                None,
                None,
                SmpMockConfig {
                    omit_reset_connection_ack: omit_ack,
                    ..Default::default()
                },
                false,
            );
            processor.is_authenticated = true;

            // Prepare handle 1 via sp_prepexec.
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::RpcRequest,
                0x01,
                &prepexec_body("SELECT 1"),
            ));
            let prep = message_payload(
                &processor
                    .process_packet(&mut tokio::io::empty())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            let h1 = returned_handle(&prep);
            assert_eq!(h1, 1);

            // Single-packet IGNORE | RESETCONNECTION withdraws without clearing plans or emitting ENVCHANGE 18.
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::SqlBatch,
                0x01 | 0x02 | reset_bit,
                &batch_body("SELECT 1"),
            ));
            let withdrawn_single = message_payload(
                &processor
                    .process_packet(&mut tokio::io::empty())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(token_names(&withdrawn_single), ["DONE"]);

            // Multi-packet IGNORE withdrawal with reset bit on first packet also preserves plans.
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::SqlBatch,
                reset_bit,
                &batch_body("SELECT 1"),
            ));
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::SqlBatch,
                0x01 | 0x02,
                &[],
            ));
            let withdrawn_multi = message_payload(
                &processor
                    .process_packet(&mut tokio::io::empty())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(token_names(&withdrawn_multi), ["DONE"]);

            // Handle 1 still executes and returns rows (COLMETADATA = 0x81).
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::RpcRequest,
                0x01,
                &execute_body(h1),
            ));
            let exec_before = message_payload(
                &processor
                    .process_packet(&mut tokio::io::empty())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(exec_before[0], 0x81);

            // Applied reset clears pre-reset plans regardless of omit_reset_connection_ack.
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::SqlBatch,
                0x01 | reset_bit,
                &batch_body("SELECT 1"),
            ));
            let reset_reply = message_payload(
                &processor
                    .process_packet(&mut tokio::io::empty())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            if omit_ack {
                assert_eq!(reset_reply[0], 0x81);
            } else {
                assert_eq!(&reset_reply[..6], &[0xE3, 3, 0, 0x12, 0, 0]);
                assert_eq!(reset_reply[6], 0x81);
            }

            // Handle 1 is now unknown -> empty DONE (no COLMETADATA).
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::RpcRequest,
                0x01,
                &execute_body(h1),
            ));
            let exec_after = message_payload(
                &processor
                    .process_packet(&mut tokio::io::empty())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(token_names(&exec_after), ["DONE"]);

            // Re-preparing advances the handle ID monotonically to 2.
            processor.buffer_mut().extend_from_slice(&packet(
                PacketType::RpcRequest,
                0x01,
                &prepexec_body("SELECT 1"),
            ));
            let prep2 = message_payload(
                &processor
                    .process_packet(&mut tokio::io::empty())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(returned_handle(&prep2), 2);
        }
    }

    /// Changing packet type in the middle of an unfinished non-SMP request
    /// (without ending it with `EOM | IGNORE`, MS-TDS 2.2.1.7) must return a
    /// protocol error and close the connection rather than discarding the
    /// unfinished message and executing the second packet.
    #[tokio::test]
    async fn unfinished_request_rejects_packet_type_change_on_non_smp() {
        let cases = [
            (
                "non-EOM RpcRequest followed by SqlBatch",
                PacketType::RpcRequest,
                PacketType::SqlBatch,
                batch_body("SELECT 1"),
            ),
            (
                "non-EOM SqlBatch followed by RpcRequest",
                PacketType::SqlBatch,
                PacketType::RpcRequest,
                batch_body("SELECT 1"),
            ),
            (
                "non-EOM SqlBatch followed by TransactionManager",
                PacketType::SqlBatch,
                PacketType::TransactionManager,
                [&4u32.to_le_bytes()[..], &5u16.to_le_bytes(), &[0, 0]].concat(),
            ),
            (
                "non-EOM TransactionManager followed by SqlBatch",
                PacketType::TransactionManager,
                PacketType::SqlBatch,
                batch_body("SELECT 1"),
            ),
            (
                "non-EOM SqlBatch followed by Attention",
                PacketType::SqlBatch,
                PacketType::Attention,
                Vec::new(),
            ),
            (
                "non-EOM RpcRequest followed by Attention",
                PacketType::RpcRequest,
                PacketType::Attention,
                Vec::new(),
            ),
            (
                "non-EOM RpcRequest followed by SqlBatch EOM|IGNORE",
                PacketType::RpcRequest,
                PacketType::SqlBatch,
                Vec::new(),
            ),
        ];

        for (case, first_type, second_type, second_body) in &cases {
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let mut processor =
                ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
            processor.is_authenticated = true;
            let second_status = if case.contains("IGNORE") { 0x03 } else { 0x01 };
            processor
                .buffer_mut()
                .extend_from_slice(&packet(*first_type, 0x00, &[0x04, 0, 0, 0]));
            processor.buffer_mut().extend_from_slice(&packet(
                *second_type,
                second_status,
                second_body,
            ));
            let err = processor
                .process_packet(&mut tokio::io::empty())
                .await
                .expect_err(&format!("{case} must return ProtocolError"));
            assert!(
                matches!(err, ProtocolError::Protocol(_)),
                "{case}: expected ProtocolError::Protocol, got {err:?}"
            );
        }

        // Socket-level check: non-EOM RPC followed by SELECT 1 closes with immediate EOF.
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&MINIMAL_PRELOGIN).await.unwrap();
        read_tds_reply(&mut client).await;
        client
            .write_all(&packet(PacketType::Login7, 0x01, &[0u8; 94]))
            .await
            .unwrap();
        assert_eq!(read_tds_reply(&mut client).await[0], 0xad);

        let bad_seq = [
            packet(PacketType::RpcRequest, 0x00, &[0x04, 0, 0, 0]),
            packet(PacketType::SqlBatch, 0x01, &batch_body("SELECT 1")),
        ]
        .concat();
        client.write_all(&bad_seq).await.unwrap();
        let mut reply = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_millis(500), client.read(&mut reply))
            .await
            .expect("server must close immediately on mid-request type change")
            .unwrap();
        assert_eq!(n, 0, "mid-request packet-type change must close socket");

        // A different packet type must not dispatch before LOGIN7 reaches EOM either.
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&MINIMAL_PRELOGIN).await.unwrap();
        read_tds_reply(&mut client).await;
        let interrupted = [
            packet(PacketType::Login7, 0, &[0; 64]),
            packet(PacketType::Attention, 1, &[]),
        ]
        .concat();
        client.write_all(&interrupted).await.unwrap();
        let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut reply))
            .await
            .expect("server must close on interrupted LOGIN7")
            .unwrap();
        assert_eq!(n, 0, "interrupted LOGIN7 must close without a reply");

        shutdown_tx.send(()).unwrap();
        let _ = task.await;
    }

    /// MS-TDS 2.2.6.4 caps LOGIN7 at 128K-1 bytes. The cap applies while packets
    /// accumulate, so a client that never sends EOM is closed rather than buffered.
    #[tokio::test]
    async fn multi_packet_login7_is_capped_at_128k_minus_one() {
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        for (len, eom, accepted) in [
            (131_071, true, true),
            (131_072, true, false),
            (131_072, false, false),
        ] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(&MINIMAL_PRELOGIN).await.unwrap();
            read_tds_reply(&mut client).await;
            let login = vec![0u8; len];
            let chunks: Vec<_> = login.chunks(4088).collect();
            for (i, chunk) in chunks.iter().enumerate() {
                let status = u8::from(eom && i + 1 == chunks.len());
                client
                    .write_all(&packet(PacketType::Login7, status, chunk))
                    .await
                    .unwrap();
            }
            if accepted {
                assert_eq!(read_tds_reply(&mut client).await[0], 0xad, "{len} bytes");
                continue;
            }
            let mut reply = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut reply))
                .await
                .unwrap_or_else(|_| panic!("{len} bytes (EOM {eom}) must close the connection"))
                .unwrap();
            assert_eq!(n, 0, "{len} bytes (EOM {eom}) must close without a reply");
        }

        shutdown_tx.send(()).unwrap();
        let _ = task.await;
    }

    /// LOGIN7 is the only message this reassembly caps. SQL Server 2025 LocalDB ran a
    /// 2,097,188-byte batch and an RPC carrying an 8 MiB value, so longer batches and RPCs
    /// are reassembled and answered.
    #[tokio::test]
    async fn batches_and_rpcs_longer_than_the_login7_cap_are_answered() {
        let sql = format!("SELECT 1 /*{}*/", "x".repeat(MAX_LOGIN7_SIZE));
        let text: Vec<u8> = sql.encode_utf16().flat_map(u16::to_le_bytes).collect();
        // sp_executesql (ProcID 10) with an unnamed nvarchar(max) @stmt as one PLP chunk,
        // after a Transaction Descriptor header (MS-TDS 2.2.5.3).
        let mut rpc = vec![
            22, 0, 0, 0, 18, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0,
        ];
        rpc.extend_from_slice(&[0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xE7, 0xFF, 0xFF]);
        rpc.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]);
        rpc.extend_from_slice(&(text.len() as u64).to_le_bytes());
        rpc.extend_from_slice(&u32::try_from(text.len()).unwrap().to_le_bytes());
        rpc.extend_from_slice(&text);
        rpc.extend_from_slice(&[0; 4]);

        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        registry
            .lock()
            .await
            .register(&sql, crate::query_response::QueryResponse::select_one());
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
        processor.is_authenticated = true;
        for (kind, body) in [
            (PacketType::SqlBatch, batch_body(&sql)),
            (PacketType::RpcRequest, rpc),
        ] {
            assert!(body.len() > 2 * MAX_LOGIN7_SIZE);
            let chunks: Vec<_> = body.chunks(4088).collect();
            let packets: Vec<_> = chunks
                .iter()
                .enumerate()
                .map(|(i, chunk)| packet(kind, u8::from(i + 1 == chunks.len()), chunk))
                .collect();
            assert_eq!(
                first_token_of_reply(&mut processor, &packets).await.0,
                0x81,
                "{kind:?} of {} bytes must return COLMETADATA",
                body.len()
            );
        }
    }

    /// MS-TDS 2.2.6.5 requires `VERSION` (`0x00`, 6 bytes) as the first PRELOGIN
    /// option, terminated by `0xFF` with all option slices in bounds; invalid
    /// PRELOGIN bodies must close both plain and strict-TLS connections without
    /// answering or enabling MARS.
    #[tokio::test]
    async fn invalid_prelogin_directory_closes_plain_and_strict_connections() {
        let invalid_bodies: &[(&str, &[u8])] = &[
            ("empty body", &[]),
            ("terminator only without VERSION", &[0xFF]),
            (
                "MARS before/without VERSION",
                &[0x04, 0x00, 0x06, 0x00, 0x01, 0xFF, 0x01],
            ),
            (
                "VERSION second after MARS",
                &[
                    0x04, 0x00, 0x0B, 0x00, 0x01, 0x00, 0x00, 0x0C, 0x00, 0x06, 0xFF, 0x01, 16, 0,
                    0, 0, 0, 0,
                ],
            ),
            (
                "VERSION length 5",
                &[0x00, 0x00, 0x06, 0x00, 0x05, 0xFF, 16, 0, 0, 0, 0],
            ),
            (
                "missing TERMINATOR",
                &[0x00, 0x00, 0x05, 0x00, 0x06, 16, 0, 0, 0, 0, 0],
            ),
            (
                "MARS data overlapping directory",
                &[
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x04, 0x00, 0x01, 0xFF, 16, 0, 0, 0,
                    0, 0,
                ],
            ),
            (
                "MARS data past end",
                &[
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x11, 0x00, 0x01, 0xFF, 16, 0, 0, 0,
                    0, 0,
                ],
            ),
            (
                "MARS invalid length 2",
                &[
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x11, 0x00, 0x02, 0xFF, 16, 0, 0, 0,
                    0, 0, 0x01, 0x00,
                ],
            ),
            (
                "MARS invalid byte value 2",
                &[
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x11, 0x00, 0x01, 0xFF, 16, 0, 0, 0,
                    0, 0, 0x02,
                ],
            ),
            (
                "MARS overlapping VERSION payload",
                &[
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x0C, 0x00, 0x01, 0xFF, 0x10, 0x01,
                    0x00, 0x00, 0x00, 0x00,
                ],
            ),
            (
                "oversized ENCRYPTION (length 2) alongside MARS on",
                &[
                    0x00, 0x00, 0x10, 0x00, 0x06, 0x01, 0x00, 0x16, 0x00, 0x02, 0x04, 0x00, 0x18,
                    0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0, 0x02, 0x00, 0x01,
                ],
            ),
            (
                "zero-length client THREADID (server-only)",
                &[
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x03, 0x00, 0x11, 0x00, 0x00, 0xFF, 16, 0, 0, 0,
                    0, 0,
                ],
            ),
            (
                "unknown PRELOGIN option token 0x08 alongside MARS on",
                &[
                    0x00, 0x00, 0x10, 0x00, 0x06, 0x08, 0x00, 0x16, 0x00, 0x01, 0x04, 0x00, 0x17,
                    0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0, 0x00, 0x01,
                ],
            ),
        ];
        // MS-TDS 2.2.6.5: ENCRYPTION option values apply only to TDS 7.x and
        // are ignored by the server in TDS 8.0 strict-TLS mode.
        let pre_tls_invalid_encryption_bodies: &[(&str, &[u8])] = &[
            (
                "ENCRYPT_CLIENT_CERT with ENCRYPT_NOT_SUP (0x82)",
                &[
                    0x00, 0x00, 0x10, 0x00, 0x06, 0x01, 0x00, 0x16, 0x00, 0x01, 0x04, 0x00, 0x17,
                    0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0, 0x82, 0x01,
                ],
            ),
            (
                "reserved ENCRYPT_EXT value (0x20)",
                &[
                    0x00, 0x00, 0x10, 0x00, 0x06, 0x01, 0x00, 0x16, 0x00, 0x01, 0x04, 0x00, 0x17,
                    0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0, 0x20, 0x01,
                ],
            ),
        ];
        let valid_mars_body: &[u8] = &[
            0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x11, 0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0,
            0x01,
        ];
        let invalid_status_packets: &[(&str, u8)] = &[
            ("PRELOGIN with IGNORE (0x02)", 0x02),
            ("PRELOGIN with EOM|IGNORE (0x03)", 0x03),
            ("PRELOGIN with EOM|RESETCONNECTION (0x09)", 0x09),
            ("PRELOGIN with EOM|RESETCONNECTIONSKIPTRAN (0x11)", 0x11),
            ("PRELOGIN with EOM|IGNORE and unused bit (0x83)", 0x83),
        ];

        // 1. Plain MockTdsServer
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let store = server.connection_store();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        for (case, body) in invalid_bodies
            .iter()
            .chain(pre_tls_invalid_encryption_bodies)
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client
                .write_all(&packet(PacketType::PreLogin, 0x01, body))
                .await
                .unwrap();
            let mut reply = [0u8; 64];
            let n = tokio::time::timeout(Duration::from_millis(500), client.read(&mut reply))
                .await
                .unwrap_or_else(|_| panic!("plain PreLogin stalled on {case}"))
                .unwrap();
            assert_eq!(n, 0, "plain PreLogin must close socket on {case}");
        }
        for &(case, status) in invalid_status_packets {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client
                .write_all(&packet(PacketType::PreLogin, status, valid_mars_body))
                .await
                .unwrap();
            let mut reply = [0u8; 64];
            let res = tokio::time::timeout(Duration::from_millis(500), client.read(&mut reply))
                .await
                .unwrap_or_else(|_| panic!("plain PreLogin stalled on {case}"));
            assert!(
                matches!(res, Ok(0))
                    || matches!(res, Err(ref e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "plain PreLogin must close socket without reply on {case}, got {res:?}"
            );
        }
        // Plain EOF before PRELOGIN completes (0-byte, truncated header, truncated payload,
        // empty non-EOM continuation, non-empty non-EOM) and mid-PRELOGIN type switch must close.
        for (case, wire, half_close) in [
            ("plain 0-byte EOF before PreLogin", Vec::new(), true),
            (
                "plain truncated PreLogin header (4 bytes)",
                vec![0x12, 0x01, 0x00, 0x14],
                true,
            ),
            (
                "plain truncated PreLogin payload",
                vec![0x12, 0x01, 0x00, 0x14, 0, 0, 1, 0, 0x00, 0x00, 0x06, 0x00],
                true,
            ),
            (
                "plain empty non-EOM PreLogin continuation EOF",
                packet(PacketType::PreLogin, 0x00, &[]),
                true,
            ),
            (
                "plain non-EOM PreLogin EOF",
                packet(PacketType::PreLogin, 0x00, &valid_mars_body[..6]),
                true,
            ),
            (
                "plain mid-PreLogin type switch",
                [
                    packet(PacketType::PreLogin, 0x00, &valid_mars_body[..6]),
                    packet(PacketType::Login7, 0x01, &[0u8; 94]),
                ]
                .concat(),
                false,
            ),
            (
                "plain empty non-EOM PreLogin followed by Login7",
                [
                    packet(PacketType::PreLogin, 0x00, &[]),
                    packet(PacketType::Login7, 0x01, &[0u8; 94]),
                ]
                .concat(),
                false,
            ),
        ] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            if !wire.is_empty() {
                client.write_all(&wire).await.unwrap();
            }
            if half_close {
                client.shutdown().await.unwrap();
            }
            let mut reply = [0u8; 64];
            let res = tokio::time::timeout(Duration::from_millis(500), client.read(&mut reply))
                .await
                .unwrap_or_else(|_| panic!("{case} stalled"));
            assert!(
                matches!(res, Ok(0))
                    || matches!(res, Err(ref e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "{case} must close without reply, got {res:?}"
            );
        }
        {
            let locked = store.lock().await;
            assert!(
                locked
                    .all()
                    .keys()
                    .all(|id| !locked.smp_details(*id).is_some_and(|d| d.mars_negotiated)),
                "no rejected PreLogin may negotiate MARS"
            );
        }
        // Valid two-packet PRELOGIN (continuation + EOM) must succeed, with the
        // unused status bits 0x04/0x20/0x40/0x80 ignored (MS-TDS 2.2.3.1.2).
        for (first, last) in [(0x00, 0x01), (0x80, 0x05), (0x40, 0x81), (0x24, 0x21)] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let mut wire = packet(PacketType::PreLogin, first, &valid_mars_body[..11]);
            wire.extend_from_slice(&packet(PacketType::PreLogin, last, &valid_mars_body[11..]));
            client.write_all(&wire).await.unwrap();
            let mut hdr = [0u8; 8];
            tokio::time::timeout(Duration::from_millis(500), client.read_exact(&mut hdr))
                .await
                .expect("plain multi-packet PreLogin stalled")
                .unwrap();
            assert_eq!(
                hdr[0],
                PacketType::TabularResult as u8,
                "multi-packet PreLogin 0x{first:02x}/0x{last:02x} must receive TabularResult reply"
            );
        }
        // Valid multi-packet PRELOGIN exceeding u16::MAX (65,535) bytes:
        // VERSION (6B) + MARS=1 (1B) + max-u16 INSTOPT (65,535B) = 65,558B body.
        {
            let mut large_body = Vec::with_capacity(16 + 6 + 1 + usize::from(u16::MAX));
            // Directory: VERSION(0x00)@16 len=6, MARS(0x04)@22 len=1, INSTOPT(0x02)@23 len=65535, 0xFF
            large_body.extend_from_slice(&[
                0x00, 0x00, 16, 0x00, 6, 0x04, 0x00, 22, 0x00, 1, 0x02, 0x00, 23, 0xFF, 0xFF, 0xFF,
            ]);
            large_body.extend_from_slice(&[16, 0, 0, 0, 0, 0, 0x01]);
            large_body.resize(large_body.len() + usize::from(u16::MAX) - 1, b'a');
            large_body.push(0x00);
            assert!(large_body.len() > usize::from(u16::MAX));

            let mut client = TcpStream::connect(addr).await.unwrap();
            let chunk_cap = crate::protocol::MAX_PACKET_SIZE - PACKET_HEADER_SIZE;
            let chunks: Vec<&[u8]> = large_body.chunks(chunk_cap).collect();
            for (idx, chunk) in chunks.iter().enumerate() {
                let status = if idx + 1 == chunks.len() { 0x01 } else { 0x00 };
                client
                    .write_all(&packet(PacketType::PreLogin, status, chunk))
                    .await
                    .unwrap();
            }
            let mut hdr = [0u8; 8];
            tokio::time::timeout(Duration::from_millis(500), client.read_exact(&mut hdr))
                .await
                .expect("plain >64KiB multi-packet PreLogin stalled")
                .unwrap();
            assert_eq!(
                hdr[0],
                PacketType::TabularResult as u8,
                ">64KiB valid multi-packet PreLogin must succeed"
            );
        }
        shutdown_tx.send(()).unwrap();
        let _ = task.await;

        // 2. Strict-TLS stream handler
        for (case, body) in invalid_bodies {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(local).await.unwrap();
            let (server_sock, peer) = listener.accept().await.unwrap();
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let store = Arc::new(Mutex::new(ConnectionStore::new()));
            let handler = tokio::spawn(handle_strict_stream(
                server_sock,
                peer,
                0,
                registry,
                Arc::clone(&store),
                None,
                Arc::new(SmpMockConfig::default()),
            ));
            client
                .write_all(&packet(PacketType::PreLogin, 0x01, body))
                .await
                .unwrap();
            let mut reply = [0u8; 64];
            let n = tokio::time::timeout(Duration::from_millis(500), client.read(&mut reply))
                .await
                .unwrap_or_else(|_| panic!("strict PreLogin stalled on {case}"))
                .unwrap();
            assert_eq!(n, 0, "strict PreLogin must close socket on {case}");
            assert!(
                handler.await.unwrap().is_err(),
                "strict PreLogin must return Err on {case}"
            );
            assert!(
                !store
                    .lock()
                    .await
                    .smp_details(0)
                    .is_some_and(|d| d.mars_negotiated),
                "strict PreLogin must not set mars_negotiated on {case}"
            );
        }
        for &(case, status) in invalid_status_packets {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(local).await.unwrap();
            let (server_sock, peer) = listener.accept().await.unwrap();
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let store = Arc::new(Mutex::new(ConnectionStore::new()));
            let handler = tokio::spawn(handle_strict_stream(
                server_sock,
                peer,
                0,
                registry,
                Arc::clone(&store),
                None,
                Arc::new(SmpMockConfig::default()),
            ));
            client
                .write_all(&packet(PacketType::PreLogin, status, valid_mars_body))
                .await
                .unwrap();
            let mut reply = [0u8; 64];
            let res = tokio::time::timeout(Duration::from_millis(500), client.read(&mut reply))
                .await
                .unwrap_or_else(|_| panic!("strict PreLogin stalled on {case}"));
            assert!(
                matches!(res, Ok(0))
                    || matches!(res, Err(ref e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "strict PreLogin must close socket without reply on {case}, got {res:?}"
            );
            assert!(
                handler.await.unwrap().is_err(),
                "strict PreLogin must return Err on {case}"
            );
        }
        // Strict-TLS EOF before PRELOGIN completes (0-byte EOF, truncated header,
        // truncated payload, empty non-EOM continuation, non-empty non-EOM EOF) and
        // mid-PRELOGIN type switch must all fail.
        for (case, wire, half_close) in [
            ("strict 0-byte EOF before PreLogin", Vec::new(), true),
            (
                "strict truncated PreLogin header (4 bytes)",
                vec![0x12, 0x01, 0x00, 0x14],
                true,
            ),
            (
                "strict truncated PreLogin payload",
                vec![0x12, 0x01, 0x00, 0x14, 0, 0, 1, 0, 0x00, 0x00, 0x06, 0x00],
                true,
            ),
            (
                "strict empty non-EOM PreLogin continuation EOF",
                packet(PacketType::PreLogin, 0x00, &[]),
                true,
            ),
            (
                "strict non-EOM PreLogin EOF",
                packet(PacketType::PreLogin, 0x00, &valid_mars_body[..6]),
                true,
            ),
            (
                "strict mid-PreLogin type switch",
                [
                    packet(PacketType::PreLogin, 0x00, &valid_mars_body[..6]),
                    packet(PacketType::Login7, 0x01, &[0u8; 94]),
                ]
                .concat(),
                false,
            ),
            (
                "strict empty non-EOM PreLogin followed by Login7",
                [
                    packet(PacketType::PreLogin, 0x00, &[]),
                    packet(PacketType::Login7, 0x01, &[0u8; 94]),
                ]
                .concat(),
                false,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(local).await.unwrap();
            let (server_sock, peer) = listener.accept().await.unwrap();
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let store = Arc::new(Mutex::new(ConnectionStore::new()));
            let handler = tokio::spawn(handle_strict_stream(
                server_sock,
                peer,
                0,
                registry,
                Arc::clone(&store),
                None,
                Arc::new(SmpMockConfig::default()),
            ));
            client.write_all(&wire).await.unwrap();
            if half_close {
                client.shutdown().await.unwrap();
            }
            let mut reply = [0u8; 64];
            let res = tokio::time::timeout(Duration::from_millis(500), client.read(&mut reply))
                .await
                .unwrap_or_else(|_| panic!("{case} stalled"));
            assert!(
                matches!(res, Ok(0))
                    || matches!(res, Err(ref e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "{case} must close without reply, got {res:?}"
            );
            assert!(
                handler.await.unwrap().is_err(),
                "{case} must return Err from handler"
            );
        }
        // Strict-TLS valid two-packet PRELOGIN (0x00 + 0x01 EOM) must succeed.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(local).await.unwrap();
            let (server_sock, peer) = listener.accept().await.unwrap();
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let store = Arc::new(Mutex::new(ConnectionStore::new()));
            let handler = tokio::spawn(handle_strict_stream(
                server_sock,
                peer,
                0,
                registry,
                Arc::clone(&store),
                None,
                Arc::new(SmpMockConfig::default()),
            ));
            let mut wire = packet(PacketType::PreLogin, 0x00, &valid_mars_body[..11]);
            wire.extend_from_slice(&packet(PacketType::PreLogin, 0x01, &valid_mars_body[11..]));
            client.write_all(&wire).await.unwrap();
            let mut hdr = [0u8; 8];
            tokio::time::timeout(Duration::from_millis(500), client.read_exact(&mut hdr))
                .await
                .expect("strict multi-packet PreLogin stalled")
                .unwrap();
            assert_eq!(hdr[0], PacketType::TabularResult as u8);
            let body_len = usize::from(u16::from_be_bytes([hdr[2], hdr[3]])) - 8;
            let mut body = vec![0u8; body_len];
            tokio::time::timeout(Duration::from_millis(500), client.read_exact(&mut body))
                .await
                .expect("strict multi-packet PreLogin body stalled")
                .unwrap();
            drop(client);
            handler.await.unwrap().unwrap();
            assert!(
                store
                    .lock()
                    .await
                    .smp_details(0)
                    .is_some_and(|d| d.mars_negotiated),
                "strict multi-packet PreLogin must negotiate MARS"
            );
        }
        // Strict-TLS (TDS 8.0) ignores client ENCRYPTION option values (e.g. 0x20, 0x82)
        // when the directory and option lengths are structurally valid (MS-TDS 2.2.6.5).
        for &(case, body) in pre_tls_invalid_encryption_bodies {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(local).await.unwrap();
            let (server_sock, peer) = listener.accept().await.unwrap();
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let store = Arc::new(Mutex::new(ConnectionStore::new()));
            let handler = tokio::spawn(handle_strict_stream(
                server_sock,
                peer,
                0,
                registry,
                Arc::clone(&store),
                None,
                Arc::new(SmpMockConfig::default()),
            ));
            client
                .write_all(&packet(PacketType::PreLogin, 0x01, body))
                .await
                .unwrap();
            let mut hdr = [0u8; 8];
            tokio::time::timeout(Duration::from_millis(500), client.read_exact(&mut hdr))
                .await
                .unwrap_or_else(|_| panic!("strict PreLogin stalled on {case}"))
                .unwrap_or_else(|e| panic!("strict PreLogin must accept {case}: {e}"));
            assert_eq!(hdr[0], PacketType::TabularResult as u8, "{case}");
            let body_len = usize::from(u16::from_be_bytes([hdr[2], hdr[3]])) - 8;
            let mut resp = vec![0u8; body_len];
            tokio::time::timeout(Duration::from_millis(500), client.read_exact(&mut resp))
                .await
                .unwrap_or_else(|_| panic!("strict PreLogin body stalled on {case}"))
                .unwrap();
            drop(client);
            handler.await.unwrap().unwrap();
            assert!(
                store
                    .lock()
                    .await
                    .smp_details(0)
                    .is_some_and(|d| d.mars_negotiated),
                "strict PreLogin must ignore ENCRYPTION value and negotiate MARS on {case}"
            );
        }

        // 3. Legacy handle_connection: EOF before PRELOGIN completes must return Err.
        for (case, wire) in [
            ("legacy 0-byte EOF before PreLogin", Vec::new()),
            (
                "legacy truncated PreLogin header (4 bytes)",
                vec![0x12, 0x01, 0x00, 0x14],
            ),
            (
                "legacy truncated PreLogin payload",
                vec![0x12, 0x01, 0x00, 0x14, 0, 0, 1, 0, 0x00, 0x00, 0x06, 0x00],
            ),
            (
                "legacy empty non-EOM PreLogin continuation EOF",
                packet(PacketType::PreLogin, 0x00, &[]),
            ),
            (
                "legacy empty non-EOM PreLogin followed by Login7",
                [
                    packet(PacketType::PreLogin, 0x00, &[]),
                    packet(PacketType::Login7, 0x01, &[0u8; 94]),
                ]
                .concat(),
            ),
            (
                "legacy direct Login7 without PreLogin",
                packet(PacketType::Login7, 0x01, &[0u8; 94]),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(local).await.unwrap();
            let (server_sock, peer) = listener.accept().await.unwrap();
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let handler = tokio::spawn(handle_connection(server_sock, peer, registry));
            if !wire.is_empty() {
                client.write_all(&wire).await.unwrap();
            }
            client.shutdown().await.unwrap();
            let mut reply = [0u8; 64];
            let res = tokio::time::timeout(Duration::from_millis(500), client.read(&mut reply))
                .await
                .unwrap_or_else(|_| panic!("{case} stalled"));
            assert!(
                matches!(res, Ok(0))
                    || matches!(res, Err(ref e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "{case} must close without reply, got {res:?}"
            );
            assert!(
                handler.await.unwrap().is_err(),
                "{case} must return Err from legacy handler"
            );
        }
    }

    /// Bytes already read into `ConnectionProcessor`'s buffer after `LOGIN7`
    /// (such as a coalesced SMP `SYN` + `DATA`, a partial SMP frame, or a
    /// malformed SMP frame) must be preserved across the handoff into
    /// `run_smp_connection` on both plain and strict-TLS connections.
    #[tokio::test]
    async fn smp_handoff_preserves_buffered_frames_coalesced_after_login7() {
        use crate::smp::{SMP_HEADER_SIZE, SmpHeader};

        let mars_prelogin = [
            0x12, 1, 0, 0x20, 0, 0, 1, 0, 0, 0, 0x10, 0, 6, 1, 0, 0x16, 0, 1, 4, 0, 0x17, 0, 1,
            0xFF, 16, 0, 0, 0, 0, 0, 2, 1,
        ];
        let login7 = packet(PacketType::Login7, 0x01, &[0u8; 94]);
        let encode_frame = |hdr: SmpHeader, payload: &[u8]| -> Vec<u8> {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            hdr.encode(&mut raw);
            [&raw[..], payload].concat()
        };
        let mut batch_all_headers = 22u32.to_le_bytes().to_vec();
        batch_all_headers.extend_from_slice(&18u32.to_le_bytes());
        batch_all_headers.extend_from_slice(&2u16.to_le_bytes());
        batch_all_headers.extend_from_slice(&0u64.to_le_bytes());
        batch_all_headers.extend_from_slice(&1u32.to_le_bytes());
        batch_all_headers.extend("SELECT 1".encode_utf16().flat_map(u16::to_le_bytes));
        let select_1_pkt = packet(PacketType::SqlBatch, 0x01, &batch_all_headers);
        let syn_frame = encode_frame(SmpHeader::syn(0, 4), &[]);
        let data_frame = encode_frame(SmpHeader::data(0, select_1_pkt.len(), 1, 4), &select_1_pkt);
        let mut bad_smid_frame = syn_frame.clone();
        bad_smid_frame[0] = 0x52;

        // SID 0's answer to `data_frame`, and nothing else: a second login
        // reply would fail the SMP header decode.
        async fn read_select_1(client: &mut TcpStream) {
            let mut smp_hdr = [0u8; SMP_HEADER_SIZE];
            tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut smp_hdr))
                .await
                .expect("SYN+DATA after LOGIN7 must produce SMP DATA reply")
                .unwrap();
            let decoded = SmpHeader::decode(&smp_hdr).unwrap();
            assert_eq!((decoded.sid, decoded.seqnum), (0, 1));
            let mut payload = vec![0u8; decoded.payload_len()];
            client.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload[PACKET_HEADER_SIZE], 0x81); // COLMETADATA
        }

        let split_login7 = [
            packet(PacketType::Login7, 0x00, &[0u8; 64]),
            packet(PacketType::Login7, 0x01, &[0u8; 30]),
        ];

        // 1. Plain connection: coalesced LOGIN7 + SYN + DATA answers SELECT 1 on SID 0,
        //    coalesced LOGIN7 + partial SYN followed by tail opens SID 0, and
        //    coalesced LOGIN7 + malformed SMP frame closes and records the violation.
        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let store = server.connection_store();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        // 1a. Complete SYN + DATA coalesced with LOGIN7 (and PRELOGIN coalesced too).
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let coalesced = [&mars_prelogin[..], &login7, &syn_frame, &data_frame].concat();
            client.write_all(&coalesced).await.unwrap();
            read_tds_reply(&mut client).await; // PreLogin reply
            read_tds_reply(&mut client).await; // Login7 reply
            let mut smp_hdr = [0u8; SMP_HEADER_SIZE];
            tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut smp_hdr))
                .await
                .expect("coalesced SYN+DATA after LOGIN7 must produce SMP DATA reply")
                .unwrap();
            let decoded = SmpHeader::decode(&smp_hdr).unwrap();
            assert_eq!((decoded.sid, decoded.seqnum), (0, 1));
            let mut payload = vec![0u8; decoded.payload_len()];
            client.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload[PACKET_HEADER_SIZE], 0x81); // COLMETADATA
        }

        // 1b. Partial SMP frame coalesced with LOGIN7, finished on the next write.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(&mars_prelogin).await.unwrap();
            read_tds_reply(&mut client).await;
            let combined = [&syn_frame[..], &data_frame[..]].concat();
            let (head, tail) = combined.split_at(10);
            client
                .write_all(&[&login7[..], head].concat())
                .await
                .unwrap();
            read_tds_reply(&mut client).await;
            client.write_all(tail).await.unwrap();
            let mut smp_hdr = [0u8; SMP_HEADER_SIZE];
            tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut smp_hdr))
                .await
                .expect("partial SMP frame coalesced after LOGIN7 must complete")
                .unwrap();
            let decoded = SmpHeader::decode(&smp_hdr).unwrap();
            assert_eq!((decoded.sid, decoded.seqnum), (0, 1));
            let mut payload = vec![0u8; decoded.payload_len()];
            client.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload[PACKET_HEADER_SIZE], 0x81);
        }

        // 1c. Malformed SMP frame coalesced with LOGIN7 closes and records the violation.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(&mars_prelogin).await.unwrap();
            read_tds_reply(&mut client).await;
            client
                .write_all(&[&login7[..], &bad_smid_frame[..]].concat())
                .await
                .unwrap();
            read_tds_reply(&mut client).await;
            let mut extra = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut extra))
                .await
                .expect("malformed coalesced SMP frame must close connection")
                .unwrap();
            assert_eq!(n, 0);
        }

        async fn expect_no_login_reply(client: &mut TcpStream) {
            let mut early = [0u8; 1];
            assert!(
                tokio::time::timeout(Duration::from_millis(200), client.read(&mut early))
                    .await
                    .is_err(),
                "LOGIN7 without EOM must not be answered"
            );
        }

        // 1d. MS-TDS 2.2.3.1.2: a LOGIN7 split across packets is answered once,
        //     after EOM, and only the bytes after it reach the SMP engine.
        {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(&mars_prelogin).await.unwrap();
            read_tds_reply(&mut client).await;
            client.write_all(&split_login7[0]).await.unwrap();
            expect_no_login_reply(&mut client).await;
            client
                .write_all(&[&split_login7[1][..], &syn_frame, &data_frame].concat())
                .await
                .unwrap();
            assert_eq!(read_tds_reply(&mut client).await[0], 0xad);
            read_select_1(&mut client).await;
        }

        shutdown_tx.send(()).unwrap();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let locked = store.lock().await;
                if locked.all().len() == 4
                    && locked
                        .all()
                        .keys()
                        .all(|&id| locked.is_transport_closed(id))
                {
                    break;
                }
                drop(locked);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("all 4 plain connections must close");
        let locked = store.lock().await;
        let ids: Vec<u64> = locked.all().keys().copied().collect();
        for id in [ids[0], ids[1], ids[3]] {
            let details = locked.smp_details(id).unwrap();
            assert!(details.protocol_violations.is_empty(), "connection {id}");
            assert_eq!(details.opened_sids, [0], "connection {id}");
        }
        assert_eq!(
            locked.smp_details(ids[2]).unwrap().protocol_violations,
            &["Invalid SMP SMID: 0x52"]
        );
        drop(locked);

        // 2. Strict stream: IGNORE withdraws requests, not logins.
        for (initial, login) in [
            (None, login7.clone()),
            (None, split_login7.concat()),
            (Some(&split_login7[0]), split_login7[1].clone()),
            (None, packet(PacketType::Login7, 0x03, &[0; 94])),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local = listener.local_addr().unwrap();
            let mut client = TcpStream::connect(local).await.unwrap();
            let (server_sock, peer) = listener.accept().await.unwrap();
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let strict_store = Arc::new(Mutex::new(ConnectionStore::new()));
            let handler = tokio::spawn(handle_strict_stream(
                server_sock,
                peer,
                0,
                registry,
                Arc::clone(&strict_store),
                None,
                Arc::new(SmpMockConfig::default()),
            ));
            if let Some(initial) = initial {
                client.write_all(&mars_prelogin).await.unwrap();
                read_tds_reply(&mut client).await;
                client.write_all(initial).await.unwrap();
                expect_no_login_reply(&mut client).await;
                let last = [&login[..], &syn_frame, &data_frame].concat();
                client.write_all(&last).await.unwrap();
            } else {
                let all = [&mars_prelogin[..], &login, &syn_frame, &data_frame].concat();
                client.write_all(&all).await.unwrap();
                read_tds_reply(&mut client).await;
            }
            assert_eq!(read_tds_reply(&mut client).await[0], 0xad); // LOGINACK
            read_select_1(&mut client).await;
            drop(client);
            handler.await.unwrap().unwrap();
            let strict_store = strict_store.lock().await;
            let details = strict_store.smp_details(0).unwrap();
            assert!(details.protocol_violations.is_empty());
            assert_eq!(details.opened_sids, [0]);
        }

        // 3. Delayed LOGIN7 (LOGIN_DELAY_KEY) with coalesced PRELOGIN + LOGIN7 + SYN + DATA:
        //    buffered SMP bytes must survive the login delay without being parsed as a TDS header.
        let delayed_server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        delayed_server.query_registry().lock().await.register(
            LOGIN_DELAY_KEY,
            crate::query_response::QueryResponse::new(Vec::new(), Vec::new())
                .with_delay(Duration::from_millis(80)),
        );
        let delayed_addr = delayed_server.local_addr();
        let delayed_store = delayed_server.connection_store();
        let (delayed_tx, delayed_rx) = tokio::sync::oneshot::channel();
        let delayed_task = tokio::spawn(delayed_server.run_with_shutdown(delayed_rx));

        {
            let mut client = TcpStream::connect(delayed_addr).await.unwrap();
            let coalesced = [&mars_prelogin[..], &login7, &syn_frame, &data_frame].concat();
            client.write_all(&coalesced).await.unwrap();
            read_tds_reply(&mut client).await; // PreLogin reply
            read_tds_reply(&mut client).await; // Delayed Login7 reply
            read_select_1(&mut client).await;
        }

        // A genuine ATTENTION (MS-TDS 4.10) cancels the delayed login, not an SMP request.
        {
            let mut client = TcpStream::connect(delayed_addr).await.unwrap();
            let attention = [0x06, 1, 0, 8, 0, 0, 1, 0];
            let coalesced = [&mars_prelogin[..], &login7, &attention].concat();
            client.write_all(&coalesced).await.unwrap();
            read_tds_reply(&mut client).await; // PreLogin reply
            assert_eq!(
                read_tds_reply(&mut client).await,
                [0xFD, 0x20, 0, 0xC1, 0, 0, 0, 0, 0, 0, 0, 0, 0], // DONE_ATTN
            );
        }

        // A bad SMID can alias the ATTENTION type, and the SID bytes its big-endian length.
        let mut cases = Vec::new();
        for (smid, length) in [(0x52, 0), (0x52, 8), (0x06, 0), (0x06, 9)] {
            bad_smid_frame[0] = smid;
            bad_smid_frame[3] = length;
            for early in [0, 7, 8, 16] {
                let mut client = TcpStream::connect(delayed_addr).await.unwrap();
                let coalesced = [&mars_prelogin[..], &login7, &bad_smid_frame[..early]].concat();
                client.write_all(&coalesced).await.unwrap();
                read_tds_reply(&mut client).await; // PreLogin reply
                assert_eq!(read_tds_reply(&mut client).await[0], 0xad); // LOGINACK
                client.write_all(&bad_smid_frame[early..]).await.unwrap();
                let mut extra = [0u8; 16];
                let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut extra))
                    .await
                    .expect("malformed SMP must close")
                    .unwrap();
                assert_eq!(n, 0, "{smid:#04x}, length {length}, {early} early bytes");
                cases.push((smid, length, early));
            }
        }

        delayed_tx.send(()).unwrap();
        let _ = delayed_task.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !{
                let locked = delayed_store.lock().await;
                (0..2 + cases.len() as u64).all(|id| locked.is_transport_closed(id))
            } {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("delayed login connections must close");
        let delayed_store = delayed_store.lock().await;
        assert!(
            delayed_store
                .smp_details(0)
                .unwrap()
                .protocol_violations
                .is_empty()
        );
        assert!(!delayed_store.all()[&1].authenticated);
        let cancelled = delayed_store.smp_details(1).unwrap();
        assert!(cancelled.mars_negotiated && cancelled.opened_sids.is_empty());
        assert!(cancelled.protocol_violations.is_empty());
        for (id, (smid, length, early)) in (2..).zip(cases) {
            assert_eq!(
                delayed_store.smp_details(id).unwrap().protocol_violations,
                [format!("Invalid SMP SMID: 0x{smid:02x}")],
                "length {length}, {early} early bytes"
            );
        }
    }

    /// MS-TDS 2.2.5.3.3 requires rejecting a Trace Activity header on requests
    /// when the negotiated TDS version is below 7.4 — on non-MARS connections
    /// as well as MARS, across SQL batch, RPC, and transaction manager requests.
    #[tokio::test]
    async fn non_mars_rejects_trace_activity_below_tds_74_for_all_request_kinds() {
        use crate::protocol::TM_BEGIN_XACT;
        use crate::protocol::test_oracle::{message_payload, token_names};

        // ALL_HEADERS carrying TransactionDescriptor (18 bytes) + Trace Activity (26 bytes).
        let trace_all_headers = || -> Vec<u8> {
            let mut h = 48u32.to_le_bytes().to_vec();
            h.extend_from_slice(&18u32.to_le_bytes());
            h.extend_from_slice(&2u16.to_le_bytes());
            h.extend_from_slice(&0u64.to_le_bytes());
            h.extend_from_slice(&1u32.to_le_bytes());
            h.extend_from_slice(&26u32.to_le_bytes());
            h.extend_from_slice(&3u16.to_le_bytes());
            h.extend_from_slice(&[0u8; 20]);
            h
        };
        let batch_trace = [
            trace_all_headers(),
            "SELECT 1"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect(),
        ]
        .concat();
        // Spec-framed sp_executesql (ProcID 10) carrying `@stmt = 'SELECT 1'`.
        let mut rpc_trace = trace_all_headers();
        rpc_trace.extend_from_slice(&[0xFF, 0xFF, 10, 0, 0, 0]);
        let sql_utf16: Vec<u8> = "SELECT 1"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let sql_len = u16::try_from(sql_utf16.len()).unwrap();
        rpc_trace.push(0);
        rpc_trace.push(0);
        rpc_trace.push(0xE7);
        rpc_trace.extend_from_slice(&sql_len.to_le_bytes());
        rpc_trace.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]);
        rpc_trace.extend_from_slice(&sql_len.to_le_bytes());
        rpc_trace.extend_from_slice(&sql_utf16);
        let tm_trace = [
            trace_all_headers(),
            TM_BEGIN_XACT.to_le_bytes().to_vec(),
            vec![0, 0],
        ]
        .concat();

        let requests = [
            ("SqlBatch", PacketType::SqlBatch, batch_trace),
            ("RpcRequest", PacketType::RpcRequest, rpc_trace),
            (
                "TransactionManager",
                PacketType::TransactionManager,
                tm_trace,
            ),
        ];

        // Below TDS 7.4 (7.3B): all three request kinds reject with ERROR 50000 + DONE_ERROR,
        // and RESETCONNECTION still prepends ENVCHANGE 18 ahead of the rejection.
        for (kind, pkt_type, body) in &requests {
            for (reset_bit, expected_tokens) in [
                (0x00u8, vec!["ERROR 50000", "DONE"]),
                (0x08u8, vec!["ENVCHANGE 18", "ERROR 50000", "DONE"]),
            ] {
                let registry = Arc::new(Mutex::new(QueryRegistry::new()));
                let mut processor = ConnectionProcessor::new_with_config(
                    0,
                    "127.0.0.1:1".parse().unwrap(),
                    registry,
                    None,
                    None,
                    SmpMockConfig {
                        login_ack_tds_version: 0x730B_0003,
                        ..Default::default()
                    },
                    false,
                );
                processor.is_authenticated = true;
                processor.buffer_mut().extend_from_slice(&packet(
                    *pkt_type,
                    0x01 | reset_bit,
                    body,
                ));
                let reply = processor
                    .process_packet(&mut tokio::io::empty())
                    .await
                    .unwrap()
                    .unwrap();
                let payload = message_payload(&reply);
                assert_eq!(
                    token_names(&payload),
                    expected_tokens,
                    "TDS 7.3 {kind} (reset=0x{reset_bit:02x}) must reject Trace Activity"
                );
                // Terminal DONE carries DONE_ERROR (0x0002).
                let done = &payload[payload.len() - 13..];
                assert_eq!(done[0], 0xFD);
                assert_eq!(u16::from_le_bytes([done[1], done[2]]) & 0x0002, 0x0002);
            }
        }

        // Control: under TDS 7.4 (default), all three requests execute normally.
        for (kind, pkt_type, body) in &requests {
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let mut processor =
                ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
            processor.is_authenticated = true;
            processor
                .buffer_mut()
                .extend_from_slice(&packet(*pkt_type, 0x01, body));
            let reply = processor
                .process_packet(&mut tokio::io::empty())
                .await
                .unwrap()
                .unwrap();
            let payload = message_payload(&reply);
            if *pkt_type == PacketType::TransactionManager {
                assert_eq!(
                    token_names(&payload),
                    ["ENVCHANGE 8", "DONE"],
                    "TDS 7.4 {kind}"
                );
            } else {
                assert_eq!(payload[0], 0x81, "TDS 7.4 {kind} must return COLMETADATA");
            }
        }
    }

    #[tokio::test]
    async fn non_smp_prepare_option_error_leaves_connection_ready_for_metadata() {
        use crate::protocol::test_oracle::{
            assert_prepare_columns, assert_prepare_option_error, message_payload, prepare_requests,
        };
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        let mut processor =
            ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
        processor.is_authenticated = true;
        for (body, handle) in prepare_requests().iter().zip([None, Some(1), Some(2)]) {
            processor
                .buffer_mut()
                .extend_from_slice(&packet(PacketType::RpcRequest, 0x01, body));
            let response = processor
                .process_packet(&mut tokio::io::empty())
                .await
                .unwrap()
                .unwrap();
            let tokens = message_payload(&response);
            if let Some(id) = handle {
                assert_prepare_columns(&tokens, "", "", id);
            } else {
                assert_prepare_option_error(&tokens, "");
            }
            assert!(!processor.close_requested());
        }
    }

    /// Non-SMP `RpcRequest` dispatch distinguishes unsupported batches from malformed tails.
    #[tokio::test]
    async fn non_smp_rpc_separates_valid_multi_rpc_unsupported_from_malformed_tail() {
        use crate::protocol::test_oracle::PREPARE_WITH_METADATA;

        let mut all_headers = Vec::new();
        all_headers.extend_from_slice(&22u32.to_le_bytes());
        all_headers.extend_from_slice(&18u32.to_le_bytes());
        all_headers.extend_from_slice(&2u16.to_le_bytes());
        all_headers.extend_from_slice(&0u64.to_le_bytes());
        all_headers.extend_from_slice(&1u32.to_le_bytes());

        let valid_two_rpc = [
            &all_headers[..],
            &[0xFF, 0xFF, 10, 0, 0, 0, 0xFF, 0xFF, 0xFF, 10, 0, 0, 0],
        ]
        .concat();
        let malformed_tail = [
            &all_headers[..],
            &[0xFF, 0xFF, 10, 0, 0, 0, 0xFF, 0xFF, 0xFF, 10],
        ]
        .concat();

        for (case, body, expect_unsupported) in [
            (
                "truncated @options",
                &PREPARE_WITH_METADATA[..PREPARE_WITH_METADATA.len() - 1],
                false,
            ),
            ("valid two-RPC batch", &valid_two_rpc, true),
            ("malformed tail after BatchFlag", &malformed_tail, false),
        ] {
            let registry = Arc::new(Mutex::new(QueryRegistry::new()));
            let mut processor =
                ConnectionProcessor::new(0, "127.0.0.1:1".parse().unwrap(), registry, None);
            processor.is_authenticated = true;
            processor
                .buffer_mut()
                .extend_from_slice(&packet(PacketType::RpcRequest, 0x01, body));
            let res = processor.process_packet(&mut tokio::io::empty()).await;
            if expect_unsupported {
                assert!(
                    matches!(res, Err(ProtocolError::UnsupportedByMock(_))),
                    "{case}: expected UnsupportedByMock, got {res:?}"
                );
            } else {
                assert!(
                    matches!(res, Err(ProtocolError::Protocol(_))),
                    "{case}: expected ProtocolError::Protocol, got {res:?}"
                );
            }
        }
    }

    /// Per-frame SMP telemetry publication must emit only incremental `O(1)`
    /// deltas rather than cloning the full history on every frame, while
    /// producing the exact cumulative snapshot in `ConnectionStore` — and must
    /// re-seed a coherent snapshot across all maps once after `clear()`, then
    /// return to `O(1)` delta appends.
    #[test]
    fn smp_delta_publication_appends_incrementally_without_cloning_history() {
        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        let mut processor = ConnectionProcessor::new_with_config(
            7,
            "127.0.0.1:1".parse().unwrap(),
            registry,
            None,
            None,
            SmpMockConfig::default(),
            true,
        );
        processor.is_authenticated = true;
        processor.user_agent = Some("test-agent".to_string());
        processor.login_details.recovery_login = true;
        let mut store = ConnectionStore::new();
        store.store(&processor);

        let mut cursor = SmpPublishedCursor::from_initial(
            &processor.smp_details,
            &processor.transaction_descriptor_headers,
            &processor.transaction_manager_requests,
        );
        let mut total_delta_acks = 0usize;
        let mut total_delta_packets = 0usize;
        for i in 1..=2_000u32 {
            processor.smp_details.client_acks.push((0, i, i + 4));
            if i % 10 == 0 {
                processor.smp_details.tds_packets.push(SmpTdsPacketRecord {
                    sid: 0,
                    packet_type: 1,
                    status: 1,
                    length: 30,
                    transaction_descriptor: Some((0, 1)),
                });
                processor.transaction_descriptor_headers.push((0, 1));
            }
            let delta = cursor.take_delta(
                &processor.smp_details,
                &processor.transaction_descriptor_headers,
                &processor.transaction_manager_requests,
            );
            // Each step must emit only the newly appended items (1 ACK, 0 or 1 packet),
            // never the full accumulated history.
            assert_eq!(delta.client_acks.len(), 1);
            assert_eq!(delta.tds_packets.len(), usize::from(i % 10 == 0));
            assert_eq!(delta.tx_headers.len(), usize::from(i % 10 == 0));
            total_delta_acks += delta.client_acks.len();
            total_delta_packets += delta.tds_packets.len();
            store.apply_smp_delta(7, delta);
        }

        assert_eq!(total_delta_acks, 2_000);
        assert_eq!(total_delta_packets, 200);
        assert_eq!(store.smp_details(7), Some(&processor.smp_details));
        assert_eq!(
            store.get(7).unwrap().transaction_descriptor_headers,
            processor.transaction_descriptor_headers
        );

        // Normal frame while resident takes the O(1) delta path.
        processor.smp_details.client_acks.push((0, 2_001, 2_005));
        let seed = ConnectionSnapshotSeed::from_processor(&processor);
        assert_eq!(
            store.publish_smp_update(
                7,
                &seed,
                &mut cursor,
                &processor.smp_details,
                &processor.transaction_descriptor_headers,
                &processor.transaction_manager_requests,
            ),
            SmpPublishKind::Delta
        );

        // Clearing the store while the connection is active forces exactly one
        // coherent re-seed across connections, login_details, and smp_details.
        store.clear();
        assert_eq!(store.count(), 0);
        processor.smp_details.opened_sids.push(1);
        processor.transaction_descriptor_headers.push((0, 1));
        let seed = ConnectionSnapshotSeed::from_processor(&processor);
        assert_eq!(
            store.publish_smp_update(
                7,
                &seed,
                &mut cursor,
                &processor.smp_details,
                &processor.transaction_descriptor_headers,
                &processor.transaction_manager_requests,
            ),
            SmpPublishKind::Reseed
        );
        assert_eq!(store.count(), 1);
        assert!(store.get(7).unwrap().authenticated);
        assert_eq!(
            store.get(7).unwrap().user_agent.as_deref(),
            Some("test-agent")
        );
        assert_eq!(
            store.get(7).unwrap().transaction_descriptor_headers,
            processor.transaction_descriptor_headers
        );
        assert_eq!(store.login_details(7), Some(&processor.login_details));
        assert_eq!(store.smp_details(7), Some(&processor.smp_details));

        // The next frame returns to O(1) delta appends without duplicating history.
        processor.smp_details.client_acks.push((0, 2_002, 2_006));
        processor.transaction_descriptor_headers.push((0, 1));
        let seed = ConnectionSnapshotSeed::from_processor(&processor);
        assert_eq!(
            store.publish_smp_update(
                7,
                &seed,
                &mut cursor,
                &processor.smp_details,
                &processor.transaction_descriptor_headers,
                &processor.transaction_manager_requests,
            ),
            SmpPublishKind::Delta
        );
        assert_eq!(store.smp_details(7), Some(&processor.smp_details));
        assert_eq!(
            store.get(7).unwrap().transaction_descriptor_headers,
            processor.transaction_descriptor_headers
        );
    }

    /// Contended publication when a reader holds `ConnectionStore` without
    /// calling `clear()` must borrow accumulated histories across the lock
    /// `.await`, never eagerly copy them, preserve pre-reserved store vectors
    /// on the `Delta` path, and leave the cursor untouched if cancelled while
    /// waiting on the lock.
    #[tokio::test]
    async fn contended_smp_publish_without_clear_avoids_eager_history_copy() {
        use std::future::Future;
        use std::task::{Context, Poll};

        let registry = Arc::new(Mutex::new(QueryRegistry::new()));
        let mut processor = ConnectionProcessor::new_with_config(
            11,
            "127.0.0.1:1".parse().unwrap(),
            registry,
            None,
            None,
            SmpMockConfig::default(),
            true,
        );
        processor.is_authenticated = true;
        processor.user_agent = Some("contended-agent".to_string());
        for i in 1..=2_000u32 {
            processor.smp_details.client_acks.push((0, i, i + 4));
            if i % 10 == 0 {
                processor.transaction_descriptor_headers.push((0, 1));
            }
        }
        let store = Arc::new(Mutex::new(ConnectionStore::new()));
        {
            let mut guard = store.lock().await;
            guard.store(&processor);
            // Pre-reserve capacity so an in-place delta append keeps the exact
            // backing allocation while a re-seed replacement would move it.
            guard
                .smp_details
                .get_mut(&11)
                .unwrap()
                .client_acks
                .reserve(16);
            guard
                .connections
                .get_mut(&11)
                .unwrap()
                .transaction_descriptor_headers
                .reserve(16);
        }

        let mut publisher = StoreSmpPublisher {
            conn_id: 11,
            store: Arc::clone(&store),
            seed: ConnectionSnapshotSeed {
                addr: processor.addr,
                received_token: processor.received_token.as_deref(),
                authenticated: processor.is_authenticated,
                user_agent: processor.user_agent.as_deref(),
                received_server_name: processor.received_server_name.as_deref(),
                received_database: processor.received_database.as_deref(),
                requested_feature_ids: &processor.requested_feature_ids,
                fedauth_workflow: processor.fedauth_workflow,
                login_details: &processor.login_details,
            },
            cursor: SmpPublishedCursor::from_initial(
                &processor.smp_details,
                &processor.transaction_descriptor_headers,
                &processor.transaction_manager_requests,
            ),
            last_publish: None,
        };

        // Frame 2,001 arrives while a telemetry reader holds `store` (no `clear()`).
        processor.smp_details.client_acks.push((0, 2_001, 2_005));
        processor.transaction_descriptor_headers.push((0, 1));

        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        let (acks_ptr_before, tx_ptr_before) = {
            let guard = store.lock().await;
            let acks_ptr = guard.smp_details(11).unwrap().client_acks.as_ptr();
            let tx_ptr = guard
                .get(11)
                .unwrap()
                .transaction_descriptor_headers
                .as_ptr();

            // Polling `publish` while contended must park on `store.lock()`
            // without holding an owned `SmpConnectionDetails` or advancing `cursor`.
            {
                let lock_size = std::mem::size_of_val(&store.lock());
                let mut fut = std::pin::pin!(publisher.publish(
                    &processor.smp_details,
                    &processor.transaction_descriptor_headers,
                    &processor.transaction_manager_requests,
                ));
                assert!(
                    std::mem::size_of_val(&*fut)
                        < lock_size + std::mem::size_of::<SmpConnectionDetails>(),
                    "publish future ({} B) must borrow histories rather than hold an owned \
                     SmpConnectionDetails ({} B) across store.lock().await ({} B)",
                    std::mem::size_of_val(&*fut),
                    std::mem::size_of::<SmpConnectionDetails>(),
                    lock_size,
                );
                assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
            }
            // Dropping a parked contended future must leave the cursor intact.
            assert_eq!(publisher.cursor.client_acks, 2_000);
            assert_eq!(publisher.cursor.tx_headers, 200);
            assert_eq!(publisher.last_publish, None);
            (acks_ptr, tx_ptr)
        };

        // Now run a contended publish that completes once the reader releases
        // the lock WITHOUT calling `clear()`.
        {
            let reader_guard = store.lock().await;
            let mut fut = std::pin::pin!(publisher.publish(
                &processor.smp_details,
                &processor.transaction_descriptor_headers,
                &processor.transaction_manager_requests,
            ));
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
            drop(reader_guard);
            fut.await;
        }

        assert_eq!(publisher.last_publish, Some(SmpPublishKind::Delta));
        {
            let guard = store.lock().await;
            let smp = guard.smp_details(11).unwrap();
            let info = guard.get(11).unwrap();
            assert_eq!(smp.client_acks.len(), 2_001);
            assert_eq!(info.transaction_descriptor_headers.len(), 201);
            assert_eq!(smp.client_acks.as_ptr(), acks_ptr_before);
            assert_eq!(info.transaction_descriptor_headers.as_ptr(), tx_ptr_before);
        }

        // Contrast: contended publish when the lock holder DOES call `clear()`
        // builds the full snapshot only after acquiring the lock.
        processor.smp_details.client_acks.push((0, 2_002, 2_006));
        processor.transaction_descriptor_headers.push((0, 1));
        {
            let mut clear_guard = store.lock().await;
            let mut fut = std::pin::pin!(publisher.publish(
                &processor.smp_details,
                &processor.transaction_descriptor_headers,
                &processor.transaction_manager_requests,
            ));
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
            clear_guard.clear();
            drop(clear_guard);
            fut.await;
        }

        assert_eq!(publisher.last_publish, Some(SmpPublishKind::Reseed));
        let guard = store.lock().await;
        assert_eq!(guard.count(), 1);
        assert_eq!(guard.smp_details(11), Some(&processor.smp_details));
        assert_eq!(
            guard.get(11).unwrap().transaction_descriptor_headers,
            processor.transaction_descriptor_headers
        );
        assert_eq!(guard.login_details(11), Some(&processor.login_details));
    }

    /// Clearing `ConnectionStore` while a MARS connection is open must not hide
    /// subsequent requests from `store.all()` / `store.get()` / `login_details()`
    /// until disconnect.
    #[tokio::test]
    async fn live_mars_connection_reseeds_snapshot_after_store_clear_before_disconnect() {
        use crate::smp::{SMP_HEADER_SIZE, SmpHeader};

        let mars_prelogin = [
            0x12, 1, 0, 0x20, 0, 0, 1, 0, 0, 0, 0x10, 0, 6, 1, 0, 0x16, 0, 1, 4, 0, 0x17, 0, 1,
            0xFF, 16, 0, 0, 0, 0, 0, 2, 1,
        ];
        let login7 = packet(PacketType::Login7, 0x01, &[0u8; 94]);
        let encode_frame = |hdr: SmpHeader, payload: &[u8]| -> Vec<u8> {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            hdr.encode(&mut raw);
            [&raw[..], payload].concat()
        };
        let mut batch_body = 22u32.to_le_bytes().to_vec();
        batch_body.extend_from_slice(&18u32.to_le_bytes());
        batch_body.extend_from_slice(&2u16.to_le_bytes());
        batch_body.extend_from_slice(&0u64.to_le_bytes());
        batch_body.extend_from_slice(&1u32.to_le_bytes());
        batch_body.extend("SELECT 1".encode_utf16().flat_map(u16::to_le_bytes));
        let select_1 = packet(PacketType::SqlBatch, 0x01, &batch_body);

        let server = MockTdsServer::new("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr();
        let store = server.connection_store();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&mars_prelogin).await.unwrap();
        read_tds_reply(&mut client).await;
        client.write_all(&login7).await.unwrap();
        read_tds_reply(&mut client).await;

        let send_and_read = async |client: &mut TcpStream, frame: &[u8], expected_seq: u32| {
            client.write_all(frame).await.unwrap();
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut hdr))
                .await
                .expect("expected SMP DATA reply")
                .unwrap();
            let decoded = SmpHeader::decode(&hdr).unwrap();
            assert_eq!((decoded.sid, decoded.seqnum), (0, expected_seq));
            let mut payload = vec![0u8; decoded.payload_len()];
            client.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload[PACKET_HEADER_SIZE], 0x81);
        };

        let req1 = [
            encode_frame(SmpHeader::syn(0, 8), &[]),
            encode_frame(SmpHeader::data(0, select_1.len(), 1, 8), &select_1),
        ]
        .concat();
        send_and_read(&mut client, &req1, 1).await;

        let conn_id = {
            let guard = store.lock().await;
            let (&id, info) = guard.all().iter().next().expect("initial snapshot stored");
            assert_eq!(info.transaction_descriptor_headers.len(), 1);
            assert!(guard.smp_details(id).unwrap().mars_negotiated);
            assert!(!guard.is_transport_closed(id));
            id
        };

        // Clear while the MARS connection remains open.
        store.lock().await.clear();
        assert_eq!(store.lock().await.count(), 0);

        // Request 2 on the still-open connection must re-seed connections,
        // login_details, and smp_details before disconnect.
        let req2 = encode_frame(SmpHeader::data(0, select_1.len(), 2, 8), &select_1);
        send_and_read(&mut client, &req2, 2).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let guard = store.lock().await;
            if let Some(info) = guard.get(conn_id)
                && info.transaction_descriptor_headers.len() == 2
            {
                assert_eq!(guard.count(), 1);
                assert!(info.authenticated);
                assert!(guard.login_details(conn_id).is_some());
                let smp = guard.smp_details(conn_id).unwrap();
                assert!(smp.mars_negotiated);
                assert_eq!(smp.opened_sids, [0]);
                assert_eq!(smp.tds_packets.len(), 2);
                assert!(smp.protocol_violations.is_empty());
                assert!(!guard.is_transport_closed(conn_id));
                break;
            }
            drop(guard);
            assert!(
                tokio::time::Instant::now() < deadline,
                "live MARS connection was not re-seeded in ConnectionStore before disconnect"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Request 3 resumes incremental delta updates without duplicating history.
        let req3 = encode_frame(SmpHeader::data(0, select_1.len(), 3, 8), &select_1);
        send_and_read(&mut client, &req3, 3).await;
        {
            let guard = store.lock().await;
            let info = guard.get(conn_id).unwrap();
            assert_eq!(info.transaction_descriptor_headers.len(), 3);
            let smp = guard.smp_details(conn_id).unwrap();
            assert_eq!(smp.opened_sids, [0]);
            assert_eq!(smp.tds_packets.len(), 3);
            assert!(!guard.is_transport_closed(conn_id));
        }

        // Request 4 exercises contended publication WITHOUT `clear()` (a
        // telemetry reader holding the store lock): once released, the server
        // appends the delta in place without re-seeding or replacing vectors.
        let req4 = encode_frame(SmpHeader::data(0, select_1.len(), 4, 8), &select_1);
        let (tx_ptr_before_req4, pkts_ptr_before_req4) = {
            let mut guard = store.lock().await;
            let info = guard.connections.get_mut(&conn_id).unwrap();
            info.transaction_descriptor_headers.reserve(8);
            let tx_ptr = info.transaction_descriptor_headers.as_ptr();
            let smp = guard.smp_details.get_mut(&conn_id).unwrap();
            smp.tds_packets.reserve(8);
            let pkts_ptr = smp.tds_packets.as_ptr();
            client.write_all(&req4).await.unwrap();
            let mut peek = [0u8; 1];
            assert!(
                tokio::time::timeout(Duration::from_millis(50), client.peek(&mut peek))
                    .await
                    .is_err(),
                "reply must wait while ConnectionStore reader lock is held"
            );
            (tx_ptr, pkts_ptr)
        };
        {
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut hdr))
                .await
                .expect("expected SMP DATA reply after releasing reader lock")
                .unwrap();
            let decoded = SmpHeader::decode(&hdr).unwrap();
            assert_eq!((decoded.sid, decoded.seqnum), (0, 4));
            let mut payload = vec![0u8; decoded.payload_len()];
            client.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload[PACKET_HEADER_SIZE], 0x81);
        }
        {
            let guard = store.lock().await;
            let info = guard.get(conn_id).unwrap();
            let smp = guard.smp_details(conn_id).unwrap();
            assert_eq!(info.transaction_descriptor_headers.len(), 4);
            assert_eq!(smp.tds_packets.len(), 4);
            assert_eq!(
                info.transaction_descriptor_headers.as_ptr(),
                tx_ptr_before_req4
            );
            assert_eq!(smp.tds_packets.as_ptr(), pkts_ptr_before_req4);
            assert!(!guard.is_transport_closed(conn_id));
        }

        // Request 5 exercises contended publication WITH `clear()` under the lock.
        let req5 = encode_frame(SmpHeader::data(0, select_1.len(), 5, 8), &select_1);
        {
            let mut guard = store.lock().await;
            client.write_all(&req5).await.unwrap();
            let mut peek = [0u8; 1];
            assert!(
                tokio::time::timeout(Duration::from_millis(50), client.peek(&mut peek))
                    .await
                    .is_err(),
                "reply must wait while ConnectionStore lock is held during on_update"
            );
            guard.clear();
        }
        {
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut hdr))
                .await
                .expect("expected SMP DATA reply after releasing contended lock")
                .unwrap();
            let decoded = SmpHeader::decode(&hdr).unwrap();
            assert_eq!((decoded.sid, decoded.seqnum), (0, 5));
            let mut payload = vec![0u8; decoded.payload_len()];
            client.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload[PACKET_HEADER_SIZE], 0x81);
        }
        {
            let guard = store.lock().await;
            assert_eq!(guard.count(), 1);
            let info = guard.get(conn_id).unwrap();
            assert!(info.authenticated);
            assert_eq!(info.transaction_descriptor_headers.len(), 5);
            assert!(guard.login_details(conn_id).is_some());
            let smp = guard.smp_details(conn_id).unwrap();
            assert!(smp.mars_negotiated);
            assert_eq!(smp.opened_sids, [0]);
            assert_eq!(smp.tds_packets.len(), 5);
            assert!(!guard.is_transport_closed(conn_id));
        }

        drop(client);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !store.lock().await.is_transport_closed(conn_id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "transport did not report closed after disconnect"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let guard = store.lock().await;
        assert_eq!(
            guard
                .get(conn_id)
                .unwrap()
                .transaction_descriptor_headers
                .len(),
            5
        );
        assert_eq!(guard.smp_details(conn_id).unwrap().tds_packets.len(), 5);
        drop(guard);

        let _ = shutdown_tx.send(());
        task.await.unwrap().unwrap();
    }
}
