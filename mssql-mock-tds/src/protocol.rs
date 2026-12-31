// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! TDS Protocol implementation for the mock server

use crate::query_response::{
    ColumnDefinition, QueryRegistry, TM_BEGIN_COMPLETION_DELAY_KEY, TM_BEGIN_DELAY_KEY,
    TM_COMMIT_DELAY_KEY, TM_COMMIT_ERROR_KEY, TM_INFO_KEY, TM_ROLLBACK_DELAY_KEY, TerminalError,
};
use bytes::{Buf, BufMut, BytesMut};
use std::io;
use std::time::Duration;
use thiserror::Error;
use tracing::debug;

/// TDS Packet Header size (8 bytes)
pub const PACKET_HEADER_SIZE: usize = 8;

/// Maximum packet size
pub const MAX_PACKET_SIZE: usize = 4096;

const PLP_TYPE_LENGTH_MARKER: u16 = 0xFFFF;
pub(crate) const MAX_BOUNDED_STRING_BYTES: u16 = 8000;
/// DONE status flag: more result sets follow in this response.
const DONE_MORE: u16 = 0x0001;
/// DONE status flag: the completed statement failed (MS-TDS 2.2.7.6).
const DONE_ERROR: u16 = 0x0002;
/// SQL_Latin1_General_CP1_CI_AS per `MS-TDS 2.2.5.1.2`: LCID 0x0409 in the low
/// 20 bits of a little-endian DWORD, case-, kana- and width-insensitive
/// ColFlags (0x0D), version 0, then SortId 52. The `MS-TDS 4.4` Login Response
/// example sends these bytes in its SQL Collation ENVCHANGE. The login collation
/// unless a test chooses another.
pub const DEFAULT_COLLATION: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    #[error("Invalid packet type: {0}")]
    InvalidPacketType(u8),

    #[error("Invalid packet size: {0}")]
    InvalidPacketSize(usize),

    #[error("Protocol error: {0}")]
    Protocol(String),

    #[error("Not supported by mock: {0}")]
    UnsupportedByMock(String),
}

/// TDS Packet Types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketType {
    SqlBatch = 0x01,
    FedAuthToken = 0x08,
    PreLogin = 0x12,
    TabularResult = 0x04,
    Attention = 0x06,
    BulkLoad = 0x07,
    Login7 = 0x10,
    RpcRequest = 0x03,
    TransactionManager = 0x0E,
}

impl TryFrom<u8> for PacketType {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0x01 => Ok(PacketType::SqlBatch),
            0x08 => Ok(PacketType::FedAuthToken),
            0x12 => Ok(PacketType::PreLogin),
            0x04 => Ok(PacketType::TabularResult),
            0x06 => Ok(PacketType::Attention),
            0x07 => Ok(PacketType::BulkLoad),
            0x10 => Ok(PacketType::Login7),
            0x03 => Ok(PacketType::RpcRequest),
            0x0E => Ok(PacketType::TransactionManager),
            _ => Err(ProtocolError::InvalidPacketType(value)),
        }
    }
}

/// TDS Packet Status
#[derive(Debug, Clone, Copy)]
pub struct PacketStatus(u8);

impl PacketStatus {
    pub fn normal() -> Self {
        Self(0x00)
    }

    pub fn end_of_message() -> Self {
        Self(0x01)
    }

    /// The raw status byte (`MS-TDS 2.2.3.1.2`).
    pub fn bits(&self) -> u8 {
        self.0
    }

    pub fn is_end_of_message(&self) -> bool {
        self.0 & 0x01 != 0
    }

    /// Set with EOM when a client withdraws a partly sent message.
    pub fn is_ignore(&self) -> bool {
        self.0 & 0x02 != 0
    }

    /// MS-TDS 2.2.3.1.2: RESETCONNECTION bit (0x08).
    pub fn is_reset_connection(&self) -> bool {
        self.0 & 0x08 != 0
    }

    /// MS-TDS 2.2.3.1.2: RESETCONNECTIONSKIPTRAN bit (0x10).
    pub fn is_reset_connection_skip_tran(&self) -> bool {
        self.0 & 0x10 != 0
    }
}

/// TDS Packet Header
#[derive(Debug)]
pub struct PacketHeader {
    pub packet_type: PacketType,
    pub status: PacketStatus,
    pub length: u16,
    pub spid: u16,
    pub packet_id: u8,
    pub window: u8,
}

impl PacketHeader {
    pub fn new(packet_type: PacketType, length: u16, packet_id: u8) -> Self {
        Self {
            packet_type,
            status: PacketStatus::end_of_message(),
            length,
            spid: 0,
            packet_id,
            window: 0,
        }
    }

    pub fn parse(buf: &mut impl Buf) -> Result<Self, ProtocolError> {
        if buf.remaining() < PACKET_HEADER_SIZE {
            return Err(ProtocolError::Protocol(
                "Not enough data for header".to_string(),
            ));
        }

        let packet_type = PacketType::try_from(buf.get_u8())?;
        let status = PacketStatus(buf.get_u8());
        let length = buf.get_u16();
        // MS-TDS 2.2.3.1.3: Length counts the 8-byte header, so every caller
        // can slice the body and consume the packet without a check of its own.
        if usize::from(length) < PACKET_HEADER_SIZE {
            return Err(ProtocolError::Protocol(format!(
                "TDS packet length {length} is shorter than its {PACKET_HEADER_SIZE}-byte header"
            )));
        }
        // MS-TDS 2.2.3.1.3 caps a packet at 4,096 bytes until login negotiates
        // the size, and the mock's login ENVCHANGE keeps 4,096 (MS-TDS 2.2.7.9).
        if usize::from(length) > MAX_PACKET_SIZE {
            return Err(ProtocolError::Protocol(format!(
                "TDS packet length {length} is longer than the {MAX_PACKET_SIZE} bytes the mock \
                 negotiates"
            )));
        }
        let spid = buf.get_u16();
        let packet_id = buf.get_u8();
        let window = buf.get_u8();

        debug!(
            ?packet_type,
            ?status,
            length,
            spid,
            packet_id,
            window,
            "Parsed packet header"
        );

        Ok(Self {
            packet_type,
            status,
            length,
            spid,
            packet_id,
            window,
        })
    }

    pub fn write(&self, buf: &mut impl BufMut) {
        buf.put_u8(self.packet_type as u8);
        buf.put_u8(self.status.0);
        buf.put_u16(self.length);
        buf.put_u16(self.spid);
        buf.put_u8(self.packet_id);
        buf.put_u8(self.window);
    }
}

/// TDS Token Types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenType {
    ColMetadata = 0x81,
    Row = 0xD1,
    Done = 0xFD,
    DoneProc = 0xFE,
    DoneInProc = 0xFF,
    FedAuthInfo = 0xEE,
    EnvChange = 0xE3,
    LoginAck = 0xAD,
    Error = 0xAA,
    Info = 0xAB,
    FeatureExtAck = 0xAE,
    ReturnStatus = 0x79,
    ReturnValue = 0xAC,
}

/// Session recovery feature extension ID
pub const FEATURE_EXT_SESSION_RECOVERY: u8 = 0x01;
/// FedAuth feature extension ID
pub const FEATURE_EXT_FEDAUTH: u8 = 0x02;
/// Data Classification feature extension ID
pub const FEATURE_EXT_DATA_CLASSIFICATION: u8 = 0x09;
/// JSON feature extension ID
pub const FEATURE_EXT_JSON: u8 = 0x0D;
/// Enhanced Routing feature extension ID
pub const FEATURE_EXT_ENHANCED_ROUTING: u8 = 0x0F;
pub const FEATURE_EXT_USER_AGENT: u8 = 0x10;
/// FedAuth terminator
pub const FEATURE_EXT_TERMINATOR: u8 = 0xFF;

/// Parsed Login7 authentication info
#[derive(Debug, Clone, Default)]
pub struct Login7AuthInfo {
    /// Whether FedAuth feature was present
    pub has_fedauth: bool,
    /// Access token bytes (UTF-16LE encoded) if present
    pub access_token_bytes: Option<Vec<u8>>,
    /// FedAuth library type (0x01 = SecurityToken, 0x02 = MSAL)
    pub fedauth_library: u8,
    /// MSAL workflow byte (MS-TDS 2.2.6.4: 0x01 password, 0x02 integrated,
    /// 0x03 interactive/other) when the library is MSAL.
    pub fedauth_workflow: Option<u8>,
    /// Server name from Login7 packet (the data source string sent by client)
    pub server_name: Option<String>,
    /// User Agent string from Login7 packet (if present)
    pub user_agent: Option<String>,
    /// Data Classification version requested in Login7 feature `0x09` (if present)
    pub data_classification_version: Option<u8>,
    /// Database requested in the Login7 packet (if any)
    pub database: Option<String>,
    /// Every FeatureExt id the Login7 packet carried, in order
    pub feature_ids: Vec<u8>,
}

/// Decodes the UTF-16LE string that the Login7 offset/length pair at `entry` points to.
pub(crate) fn read_login7_string(data: &[u8], entry: usize) -> Option<String> {
    let offset = u16::from_le_bytes([*data.get(entry)?, *data.get(entry + 1)?]) as usize;
    let chars = u16::from_le_bytes([*data.get(entry + 2)?, *data.get(entry + 3)?]) as usize;
    if chars == 0 {
        return None;
    }
    let bytes = data.get(offset..offset + chars * 2)?;
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    String::from_utf16(&units).ok()
}

/// Parse Login7 packet to extract FedAuth feature extension with access token
pub fn parse_login7_auth(packet_data: &[u8]) -> Login7AuthInfo {
    parse_login7(packet_data).0
}

/// What a Login7 SESSIONRECOVERY feature asked the server to restore. Kept out
/// of [`Login7AuthInfo`] so that published struct keeps its shape.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SessionRecoveryRequest {
    /// The feature carried session state, which only a reconnect does.
    pub(crate) carries_session_state: bool,
    /// `RecoveryDatabase` of `SessionRecoveryDataToBe`, absent when it keeps
    /// the initial database.
    pub(crate) database: Option<String>,
}

/// The `RecoveryDatabase` of `SessionRecoveryDataToBe`, which follows
/// `InitSessionRecoveryData` (MS-TDS 2.2.6.4 SESSIONRECOVERY). Each block starts
/// with a DWORD `Length` that excludes itself, and a database equal to the
/// initial one is sent with length 0.
fn replayed_recovery_database(feature_data: &[u8]) -> Option<String> {
    let initial_len = u32::from_le_bytes(*feature_data.first_chunk::<4>()?) as usize;
    let second_block = feature_data.get(initial_len.checked_add(4)?..)?;
    let replayed_len = u32::from_le_bytes(*second_block.first_chunk::<4>()?) as usize;
    let replayed = second_block.get(4..replayed_len.checked_add(4)?)?;
    let chars = usize::from(*replayed.first()?);
    if chars == 0 {
        return None;
    }
    let units: Vec<u16> = replayed
        .get(1..1 + chars * 2)?
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    String::from_utf16(&units).ok()
}

/// [`parse_login7_auth`], plus what the session-recovery feature asked to
/// restore.
pub(crate) fn parse_login7(packet_data: &[u8]) -> (Login7AuthInfo, SessionRecoveryRequest) {
    let mut auth_info = Login7AuthInfo::default();
    let mut recovery = SessionRecoveryRequest::default();

    // Login7 packet structure (offsets from start of Login7 body after TDS header):
    // - 4 bytes: Length (offset 0)
    // - 4 bytes: TDSVersion (offset 4)
    // - 4 bytes: PacketSize (offset 8)
    // - 4 bytes: ClientProgVer (offset 12)
    // - 4 bytes: ClientPID (offset 16)
    // - 4 bytes: ConnectionID (offset 20)
    // - 1 byte: OptionFlags1 (offset 24)
    // - 1 byte: OptionFlags2 (offset 25)
    // - 1 byte: TypeFlags (offset 26)
    // - 1 byte: OptionFlags3 (offset 27) <-- Contains FeatureExt flag
    // - 4 bytes: ClientTimezone (offset 28)
    // - 4 bytes: ClientLCID (offset 32)
    // - Variable length offset/length pairs start at offset 36
    //   Each pair is 4 bytes: 2 bytes offset (from start of packet), 2 bytes length (in chars)
    //   Order: HostName, UserName, Password, AppName, ServerName, ...
    //   ServerName is at offset 36 + 16 = 52 (5th entry, 0-indexed as 4)

    // The packet_body should already have TDS header stripped (done in server.rs)
    let data = packet_data;

    if data.len() < 56 {
        debug!("Login7 packet too short for server name parsing");
        return (auth_info, recovery);
    }

    // Parse ServerName from offset table
    // ServerName offset/length is at bytes 52-55 (5th entry in offset table)
    let server_name_offset = u16::from_le_bytes([data[52], data[53]]) as usize;
    let server_name_length = u16::from_le_bytes([data[54], data[55]]) as usize; // length in chars

    if server_name_length > 0 && server_name_offset + server_name_length * 2 <= data.len() {
        // ServerName is UTF-16LE encoded, length is in characters
        let server_name_bytes =
            &data[server_name_offset..server_name_offset + server_name_length * 2];
        let u16_chars: Vec<u16> = server_name_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        if let Ok(server_name) = String::from_utf16(&u16_chars) {
            debug!("Login7 ServerName: '{}'", server_name);
            auth_info.server_name = Some(server_name);
        }
    }

    // ibDatabase/cchDatabase is the 9th offset-table entry.
    auth_info.database = read_login7_string(data, 68);

    // Read OptionFlags3 at offset 27
    let option_flags3 = data[27];
    let has_feature_ext = (option_flags3 & 0x10) != 0; // Bit 4 indicates FeatureExt presence

    debug!(
        "Login7 OptionFlags3: 0x{:02X}, has_feature_ext: {}",
        option_flags3, has_feature_ext
    );

    if !has_feature_ext {
        debug!("Login7 does not have feature extension");
        return (auth_info, recovery);
    }

    // The FeatureExt entry in the Login7 offset table is at bytes 56-59
    // (6th entry: HostName@36, UserName@40, Password@44, AppName@48, ServerName@52, FeatureExt@56)
    // It contains an offset (2 bytes) and length (2 bytes) pointing to a DWORD in the variable data.
    // That DWORD is the actual offset to the feature extension list.
    if data.len() < 60 {
        debug!("Login7 packet too short for FeatureExt offset table entry");
        return (auth_info, recovery);
    }

    let feat_ext_ptr_offset = u16::from_le_bytes([data[56], data[57]]) as usize;

    // Read the DWORD at feat_ext_ptr_offset — this is the actual offset to feature extension data
    if feat_ext_ptr_offset + 4 > data.len() {
        debug!(
            "FeatureExt pointer offset {} out of bounds (packet len {})",
            feat_ext_ptr_offset,
            data.len()
        );
        return (auth_info, recovery);
    }

    let feature_ext_offset = u32::from_le_bytes([
        data[feat_ext_ptr_offset],
        data[feat_ext_ptr_offset + 1],
        data[feat_ext_ptr_offset + 2],
        data[feat_ext_ptr_offset + 3],
    ]) as usize;

    debug!(
        "FeatureExt pointer at offset {}, points to feature data at offset {}",
        feat_ext_ptr_offset, feature_ext_offset
    );

    if feature_ext_offset >= data.len() {
        debug!(
            "FeatureExt data offset {} out of bounds (packet len {})",
            feature_ext_offset,
            data.len()
        );
        return (auth_info, recovery);
    }

    // Parse feature extension entries starting at feature_ext_offset
    // Format: 1 byte FeatureId, 4 bytes FeatureDataLen, N bytes FeatureData
    // Terminated by 0xFF
    let mut i = feature_ext_offset;
    while i < data.len() {
        let feature_id = data[i];
        if feature_id == FEATURE_EXT_TERMINATOR {
            break;
        }

        if i + 5 > data.len() {
            break;
        }

        let feat_len =
            u32::from_le_bytes([data[i + 1], data[i + 2], data[i + 3], data[i + 4]]) as usize;
        let Some(feat_end) = i.checked_add(5).and_then(|s| s.checked_add(feat_len)) else {
            break;
        };
        if feat_end > data.len() {
            break;
        }
        let feat_data = &data[i + 5..feat_end];
        auth_info.feature_ids.push(feature_id);

        if feature_id == FEATURE_EXT_FEDAUTH {
            auth_info.has_fedauth = true;

            if !feat_data.is_empty() {
                let options = feat_data[0];
                auth_info.fedauth_library = (options >> 1) & 0x03;

                if auth_info.fedauth_library == 0x02 {
                    auth_info.fedauth_workflow = feat_data.get(1).copied();
                }

                if auth_info.fedauth_library == 0x01 && feat_data.len() > 5 {
                    let token_len = u32::from_le_bytes([
                        feat_data[1],
                        feat_data[2],
                        feat_data[3],
                        feat_data[4],
                    ]) as usize;

                    if token_len <= feat_data.len() - 5 {
                        auth_info.access_token_bytes = Some(feat_data[5..5 + token_len].to_vec());
                        debug!("Parsed access token from Login7: {} bytes", token_len);
                    }
                }
            }
        } else if feature_id == FEATURE_EXT_DATA_CLASSIFICATION && feat_data.len() == 1 {
            // MS-TDS 2.2.6.4: Data Classification request FeatureData is a 1-byte version.
            auth_info.data_classification_version = Some(feat_data[0]);
        } else if feature_id == FEATURE_EXT_SESSION_RECOVERY {
            recovery.carries_session_state = !feat_data.is_empty();
            recovery.database = replayed_recovery_database(feat_data);
        } else if feature_id == FEATURE_EXT_USER_AGENT {
            if feat_data.len().is_multiple_of(2) {
                let u16_chars: Vec<u16> = feat_data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|chunk| u16::from_le_bytes(*chunk))
                    .collect();
                if let Ok(user_agent) = String::from_utf16(&u16_chars) {
                    debug!("Parsed UserAgent from Login7 (len: {})", user_agent.len());
                    auth_info.user_agent = Some(user_agent);
                }
            } else {
                debug!(
                    "Skipping UserAgent FeatureExtension due to odd data length: {}",
                    feat_len
                );
            }
        }

        // Skip to next feature entry
        i = feat_end;
    }

    (auth_info, recovery)
}

/// Validates a client PRELOGIN option directory and returns whether `MARS` (`0x04`)
/// was requested (`MS-TDS 2.2.6.5`).
///
/// Enforces `[MS-TDS] 2.2.6.5` on a client `PRELOGIN` body under pre-TLS
/// (TDS 7.x) rules:
/// - `VERSION` (`0x00`, 6 bytes) is the required first option token,
/// - `TERMINATOR` (`0xFF`) ends the option directory,
/// - no option token repeats and no undefined token (`0x08..=0xFE`) appears,
/// - every option offset lies at or after the directory and within `packet_body`,
/// - non-empty option payloads form a pairwise non-overlapping exact partition of
///   the data section after the directory (no overlaps, gaps, or trailing bytes),
/// - every defined option matches its spec length and client value domain
///   (`ENCRYPTION`, `INSTOPT`, 4-byte `THREADID`, `MARS`, `TRACEID`,
///   `FEDAUTHREQUIRED`, `NONCEOPT`).
pub fn parse_prelogin_mars_requested(packet_body: &[u8]) -> Result<bool, ProtocolError> {
    parse_prelogin_mars_requested_for_mode(packet_body, false)
}

/// Same as [`parse_prelogin_mars_requested`], parameterized by `strict_tls`:
/// in TDS 8.0 strict-TLS mode (`strict_tls = true`), `[MS-TDS] 2.2.6.5` states
/// that the client's `ENCRYPTION` option value is ignored (while structural
/// option-directory validation and 1-byte `ENCRYPTION` length still apply).
pub(crate) fn parse_prelogin_mars_requested_for_mode(
    packet_body: &[u8],
    strict_tls: bool,
) -> Result<bool, ProtocolError> {
    const PL_VERSION: u8 = 0x00;
    const PL_ENCRYPTION: u8 = 0x01;
    const PL_INSTOPT: u8 = 0x02;
    const PL_THREADID: u8 = 0x03;
    const PL_MARS: u8 = 0x04;
    const PL_TRACEID: u8 = 0x05;
    const PL_FEDAUTHREQUIRED: u8 = 0x06;
    const PL_NONCEOPT: u8 = 0x07;
    const PL_TERMINATOR: u8 = 0xFF;

    let mut pos = 0usize;
    let mut entries = Vec::new();
    let data_start = loop {
        let Some(&token) = packet_body.get(pos) else {
            return Err(ProtocolError::Protocol(
                "PRELOGIN option directory missing TERMINATOR (MS-TDS 2.2.6.5)".into(),
            ));
        };
        if token == PL_TERMINATOR {
            break pos + 1;
        }
        let Some(entry) = packet_body.get(pos..pos + 5) else {
            return Err(ProtocolError::Protocol(
                "PRELOGIN option directory entry is truncated (MS-TDS 2.2.6.5)".into(),
            ));
        };
        let offset = u16::from_be_bytes([entry[1], entry[2]]) as usize;
        let length = u16::from_be_bytes([entry[3], entry[4]]) as usize;
        entries.push((token, offset, length));
        pos += 5;
    };

    // MS-TDS 2.2.6.5: VERSION MUST be the first token, and its payload is 6 bytes
    // (UL_VERSION 4 bytes + US_SUBBUILD 2 bytes); otherwise the server MUST close.
    let Some(&(first_token, _, first_len)) = entries.first() else {
        return Err(ProtocolError::Protocol(
            "PRELOGIN option directory missing required first VERSION token (MS-TDS 2.2.6.5)"
                .into(),
        ));
    };
    if first_token != PL_VERSION {
        return Err(ProtocolError::Protocol(format!(
            "PRELOGIN first token must be VERSION (0x00), got 0x{first_token:02x} (MS-TDS 2.2.6.5)"
        )));
    }
    if first_len != 6 {
        return Err(ProtocolError::Protocol(format!(
            "PRELOGIN VERSION option length must be 6, got {first_len} (MS-TDS 2.2.6.5)"
        )));
    }

    let mut seen = [false; 256];
    let mut mars_requested = false;
    let mut non_empty_ranges: Vec<(usize, usize, u8)> = Vec::with_capacity(entries.len());
    for &(token, offset, length) in &entries {
        if seen[usize::from(token)] {
            return Err(ProtocolError::Protocol(format!(
                "PRELOGIN contains duplicate option token 0x{token:02x} (MS-TDS 2.2.6.5)"
            )));
        }
        seen[usize::from(token)] = true;
        let end = offset.checked_add(length).ok_or_else(|| {
            ProtocolError::Protocol("PRELOGIN option offset + length overflow".into())
        })?;
        if offset < data_start || end > packet_body.len() {
            return Err(ProtocolError::Protocol(format!(
                "PRELOGIN option 0x{token:02x} data range {offset}..{end} is out of bounds \
                 for directory end {data_start} and body length {} (MS-TDS 2.2.6.5)",
                packet_body.len()
            )));
        }
        if length > 0 {
            non_empty_ranges.push((offset, end, token));
        }
        match token {
            PL_VERSION => {}
            PL_ENCRYPTION => {
                if length != 1 {
                    return Err(ProtocolError::Protocol(format!(
                        "PRELOGIN ENCRYPTION option length must be 1, got {length} (MS-TDS 2.2.6.5)"
                    )));
                }
                if !strict_tls {
                    let val = packet_body[offset];
                    // MS-TDS 2.2.6.5: applies to TDS 7.x only (ignored in TDS 8.0 strict mode);
                    // ENCRYPT_CLIENT_CERT (0x80) is valid only with OFF/ON/REQ, never with
                    // ENCRYPT_NOT_SUP (0x82 terminates the connection).
                    if !matches!(val, 0x00..=0x03 | 0x80 | 0x81 | 0x83) {
                        return Err(ProtocolError::Protocol(format!(
                            "PRELOGIN ENCRYPTION option value 0x{val:02x} is undefined or disallowed \
                             (MS-TDS 2.2.6.5)"
                        )));
                    }
                }
            }
            PL_INSTOPT => {
                // MS-TDS 2.2.6.5: B_INSTVALIDITY = *BYTE %x00 (NUL-terminated MBCS string,
                // or just %x00 when empty).
                if length == 0 {
                    return Err(ProtocolError::Protocol(
                        "PRELOGIN INSTOPT payload must be at least 1 byte ending in 0x00 \
                         (MS-TDS 2.2.6.5)"
                            .into(),
                    ));
                }
                let inst = &packet_body[offset..end];
                if inst.last() != Some(&0x00) || inst[..inst.len() - 1].contains(&0x00) {
                    return Err(ProtocolError::Protocol(
                        "PRELOGIN INSTOPT payload must be a NUL-terminated string (MS-TDS 2.2.6.5)"
                            .into(),
                    ));
                }
            }
            PL_THREADID if length != 4 => {
                return Err(ProtocolError::Protocol(format!(
                    "PRELOGIN client THREADID option length must be 4, got {length} \
                     (MS-TDS 2.2.6.5)"
                )));
            }
            PL_THREADID => {}
            PL_MARS => {
                if length != 1 {
                    return Err(ProtocolError::Protocol(format!(
                        "PRELOGIN MARS option length must be 1, got {length} (MS-TDS 2.2.6.5)"
                    )));
                }
                mars_requested = match packet_body[offset] {
                    0x00 => false,
                    0x01 => true,
                    other => {
                        return Err(ProtocolError::Protocol(format!(
                            "PRELOGIN MARS option value must be 0x00 or 0x01, got 0x{other:02x} \
                             (MS-TDS 2.2.6.5)"
                        )));
                    }
                };
            }
            PL_TRACEID if length != 36 => {
                return Err(ProtocolError::Protocol(format!(
                    "PRELOGIN TRACEID option length must be 36, got {length} (MS-TDS 2.2.6.5)"
                )));
            }
            PL_TRACEID => {}
            PL_FEDAUTHREQUIRED => {
                if length != 1 {
                    return Err(ProtocolError::Protocol(format!(
                        "PRELOGIN FEDAUTHREQUIRED option length must be 1, got {length} (MS-TDS 2.2.6.5)"
                    )));
                }
                // MS-TDS 2.2.6.5: if a client PRELOGIN contains FEDAUTHREQUIRED, it MUST
                // specify 0x01 (0x00 is only valid in a server PRELOGIN response).
                let val = packet_body[offset];
                if val != 0x01 {
                    return Err(ProtocolError::Protocol(format!(
                        "PRELOGIN client FEDAUTHREQUIRED option value must be 0x01, got \
                         0x{val:02x} (MS-TDS 2.2.6.5)"
                    )));
                }
            }
            PL_NONCEOPT if length != 32 => {
                return Err(ProtocolError::Protocol(format!(
                    "PRELOGIN NONCEOPT option length must be 32, got {length} (MS-TDS 2.2.6.5)"
                )));
            }
            PL_NONCEOPT => {}
            other => {
                return Err(ProtocolError::Protocol(format!(
                    "PRELOGIN contains unknown option token 0x{other:02x} (MS-TDS 2.2.6.5)"
                )));
            }
        }
    }

    // Require non-empty option payloads to partition `data_start..packet_body.len()`
    // with no overlaps, interior gaps, or unreferenced trailing bytes, while still
    // permitting valid adjacent out-of-order payload ranges.
    non_empty_ranges.sort_unstable_by_key(|&(start, end, _)| (start, end));
    let mut cursor = data_start;
    for &(start, end, token) in &non_empty_ranges {
        if start < cursor {
            return Err(ProtocolError::Protocol(format!(
                "PRELOGIN option 0x{token:02x} ({start}..{end}) overlaps earlier option ending \
                 at {cursor} (MS-TDS 2.2.6.5)"
            )));
        }
        if start > cursor {
            return Err(ProtocolError::Protocol(format!(
                "PRELOGIN contains unreferenced gap bytes {cursor}..{start} before option \
                 0x{token:02x} (MS-TDS 2.2.6.5)"
            )));
        }
        cursor = end;
    }
    if cursor != packet_body.len() {
        return Err(ProtocolError::Protocol(format!(
            "PRELOGIN contains unreferenced trailing bytes {cursor}..{} (MS-TDS 2.2.6.5)",
            packet_body.len()
        )));
    }

    Ok(mars_requested)
}

/// Build a PreLogin response packet
pub fn build_prelogin_response() -> BytesMut {
    build_prelogin_response_full(false, false, false, 16)
}

/// Build a PreLogin response packet with optional encryption support
pub fn build_prelogin_response_with_encryption(supports_encryption: bool) -> BytesMut {
    build_prelogin_response_full(supports_encryption, false, false, 16)
}

/// Build a PreLogin response packet with encryption and FedAuth support
pub fn build_prelogin_response_with_fedauth(
    supports_encryption: bool,
    supports_fedauth: bool,
) -> BytesMut {
    build_prelogin_response_full(supports_encryption, supports_fedauth, false, 16)
}

/// Build a PreLogin response packet with configurable encryption, FedAuth, MARS, and version.
pub fn build_prelogin_response_full(
    supports_encryption: bool,
    supports_fedauth: bool,
    mars_enabled: bool,
    major_version: u8,
) -> BytesMut {
    let mut response = BytesMut::new();

    // Option directory: VERSION (0x00), ENCRYPTION (0x01), MARS (0x04), optional FEDAUTH (0x06), TERMINATOR (0xFF).
    let option_count: u16 = if supports_fedauth { 4 } else { 3 };
    let data_start: u16 = option_count * 5 + 1;

    // VERSION (0x00): 6 bytes
    response.put_u8(0x00);
    response.put_u16(data_start);
    response.put_u16(6);

    // ENCRYPTION (0x01): 1 byte
    response.put_u8(0x01);
    response.put_u16(data_start + 6);
    response.put_u16(1);

    // MARS (0x04): 1 byte (MS-TDS 2.2.6.5)
    response.put_u8(0x04);
    response.put_u16(data_start + 7);
    response.put_u16(1);

    if supports_fedauth {
        // FEDAUTH (0x06): 1 byte
        response.put_u8(0x06);
        response.put_u16(data_start + 8);
        response.put_u16(1);
    }

    // TERMINATOR (0xFF)
    response.put_u8(0xFF);

    // Version data: major.0.0.0 (6 bytes)
    response.put_u8(major_version);
    response.put_u8(0x00);
    response.put_u16(0x0000);
    response.put_u16(0x0000);

    // ENCRYPTION data (1 byte)
    response.put_u8(if supports_encryption { 0x01 } else { 0x02 });

    // MARS data (1 byte): 0x01 = On, 0x00 = Off
    response.put_u8(if mars_enabled { 0x01 } else { 0x00 });

    if supports_fedauth {
        response.put_u8(0x01);
    }

    frame_message(PacketType::TabularResult, response)
}

/// Build an `ENVCHANGE` type 18 (`ResetConnection`) acknowledgement token (`MS-TDS 2.2.7.9`).
pub fn build_reset_connection_envchange_token() -> BytesMut {
    let mut token = BytesMut::with_capacity(6);
    token.put_u8(TokenType::EnvChange as u8);
    token.put_u16_le(3); // Type (1) + NewValue len 0 (1) + OldValue len 0 (1)
    token.put_u8(18); // ENVCHANGE type 18 = ResetConnection
    token.put_u8(0); // NewValue = 0x00
    token.put_u8(0); // OldValue = 0x00
    token
}

/// Prepends an `ENVCHANGE` type 18 (`ResetConnection`) token to the first TDS
/// `TabularResult` packet in `packets` (re-framing packet lengths if needed).
pub fn prepend_reset_connection_ack(packets: BytesMut) -> BytesMut {
    prepend_tokens(packets, &build_reset_connection_envchange_token())
}

/// Checks that `value` fits in a TDS `B_VARCHAR` (`MS-TDS 2.2.5.1`, at most
/// 255 UTF-16 code units, counting supplementary characters as 2 units) and
/// returns its unit count.
pub(crate) fn assert_b_varchar_len(value: &str, field: &str) -> u8 {
    let units = value.encode_utf16().count();
    u8::try_from(units).unwrap_or_else(|_| {
        panic!(
            "{field} exceeds TDS B_VARCHAR limit of {} UTF-16 code units (got {units})",
            u8::MAX
        )
    })
}

fn put_b_varchar(buf: &mut BytesMut, value: &str, field: &str) {
    let count = assert_b_varchar_len(value, field);
    buf.put_u8(count);
    for unit in value.encode_utf16() {
        buf.put_u16_le(unit);
    }
}

fn put_us_varchar(buf: &mut BytesMut, value: &str, field: &str) {
    let units = value.encode_utf16().count();
    let count = u16::try_from(units).unwrap_or_else(|_| {
        panic!(
            "{field} exceeds TDS US_VARCHAR limit of {} UTF-16 code units (got {units})",
            u16::MAX
        )
    });
    buf.put_u16_le(count);
    for unit in value.encode_utf16() {
        buf.put_u16_le(unit);
    }
}

fn checked_token_u16_len(len: usize, token: &str) -> u16 {
    u16::try_from(len).unwrap_or_else(|_| {
        panic!(
            "{token} token body length {len} exceeds TDS u16 limit ({})",
            u16::MAX
        )
    })
}

/// `ENVCHANGE` (`MS-TDS 2.2.7.9`) of the `B_VARCHAR` type `env_type` to
/// `value`, with an empty old value.
fn build_varchar_envchange_token(env_type: u8, value: &str) -> BytesMut {
    let unit_count = assert_b_varchar_len(value, "ENVCHANGE value");
    let body_len = checked_token_u16_len(1 + 1 + 2 * usize::from(unit_count) + 1, "ENVCHANGE");
    let mut token = BytesMut::with_capacity(3 + usize::from(body_len));
    token.put_u8(TokenType::EnvChange as u8);
    token.put_u16_le(body_len);
    token.put_u8(env_type);
    token.put_u8(unit_count);
    for unit in value.encode_utf16() {
        token.put_u16_le(unit);
    }
    token.put_u8(0);
    token
}

/// Database `ENVCHANGE` (`MS-TDS 2.2.7.9`, type 1) to `database`, with an
/// empty old value.
///
/// # Panics
///
/// Panics if `database` exceeds TDS `B_VARCHAR`'s 255 UTF-16 code-unit limit.
pub fn build_database_envchange_token(database: &str) -> BytesMut {
    build_varchar_envchange_token(1, database)
}

/// Language `ENVCHANGE` (`MS-TDS 2.2.7.9`, type 2) to `language`, with an
/// empty old value.
///
/// # Panics
///
/// Panics if `language` exceeds TDS `B_VARCHAR`'s 255 UTF-16 code-unit limit.
pub fn build_language_envchange_token(language: &str) -> BytesMut {
    build_varchar_envchange_token(2, language)
}

/// Prefixes a framed response with [`build_database_envchange_token`], as the
/// answer to a batch running `USE database` starts.
pub fn prepend_database_change(packets: BytesMut, database: &str) -> BytesMut {
    prepend_env_changes(packets, Some(database), None)
}

/// Prefixes a framed response with the Database and then the Language
/// `ENVCHANGE`, as the answer to a batch running `USE database` and
/// `SET LANGUAGE language` starts; unchanged when both are `None`.
pub fn prepend_env_changes(
    packets: BytesMut,
    database: Option<&str>,
    language: Option<&str>,
) -> BytesMut {
    let mut tokens = BytesMut::new();
    if let Some(database) = database {
        tokens.extend_from_slice(&build_database_envchange_token(database));
    }
    if let Some(language) = language {
        tokens.extend_from_slice(&build_language_envchange_token(language));
    }
    if tokens.is_empty() {
        return packets;
    }
    prepend_tokens(packets, &tokens)
}

/// Re-frames a response with `tokens` before its first token.
fn prepend_tokens(packets: BytesMut, tokens: &[u8]) -> BytesMut {
    if packets.len() < PACKET_HEADER_SIZE {
        return packets;
    }
    // Extract full TDS payload across all packets, prepend the tokens, and re-packetize.
    let mut payload = BytesMut::with_capacity(tokens.len() + packets.len());
    payload.extend_from_slice(tokens);
    let mut pos = 0usize;
    while pos + PACKET_HEADER_SIZE <= packets.len() {
        let len = u16::from_be_bytes([packets[pos + 2], packets[pos + 3]]) as usize;
        if len < PACKET_HEADER_SIZE || pos + len > packets.len() {
            return packets;
        }
        payload.extend_from_slice(&packets[pos + PACKET_HEADER_SIZE..pos + len]);
        pos += len;
    }
    if pos != packets.len() {
        return packets;
    }

    frame_message(PacketType::TabularResult, payload)
}

/// Build a FeatureExtAck token for FedAuth acknowledgment
pub fn build_feature_ext_ack_fedauth() -> BytesMut {
    let mut token_data = BytesMut::new();

    // FeatureExtAck token (0xAE)
    token_data.put_u8(TokenType::FeatureExtAck as u8);

    // FedAuth feature (0x02) with empty data (just acknowledge)
    token_data.put_u8(FEATURE_EXT_FEDAUTH); // Feature ID
    token_data.put_u32_le(0); // Feature data length = 0

    // Terminator
    token_data.put_u8(FEATURE_EXT_TERMINATOR);

    token_data
}

/// Build a FeatureExtAck token enabling Data Classification at `version`.
pub fn build_feature_ext_ack_data_classification(version: u8) -> BytesMut {
    build_feature_ext_ack(&[(FEATURE_EXT_DATA_CLASSIFICATION, vec![version, 1])])
}

/// Build one FeatureExtAck token acknowledging each `(feature id, data)` pair.
pub fn build_feature_ext_ack(features: &[(u8, Vec<u8>)]) -> BytesMut {
    let mut token_data = BytesMut::new();
    token_data.put_u8(TokenType::FeatureExtAck as u8);
    for (feature_id, data) in features {
        token_data.put_u8(*feature_id);
        token_data.put_u32_le(
            u32::try_from(data.len()).expect("FeatureExtAck feature payload exceeds u32"),
        );
        token_data.put_slice(data);
    }
    token_data.put_u8(FEATURE_EXT_TERMINATOR);
    token_data
}

/// Build a FeatureExtAck token answering Enhanced Routing with `is_enabled`.
pub fn build_feature_ext_ack_enhanced_routing(is_enabled: u8) -> BytesMut {
    let mut token_data = BytesMut::new();
    token_data.put_u8(TokenType::FeatureExtAck as u8);
    token_data.put_u8(FEATURE_EXT_ENHANCED_ROUTING);
    token_data.put_u32_le(1);
    token_data.put_u8(is_enabled);
    token_data.put_u8(FEATURE_EXT_TERMINATOR);
    token_data
}

/// Parse a FedAuthToken packet payload and extract the raw token bytes.
pub fn parse_fedauth_token(packet_data: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    if packet_data.len() < 8 {
        return Err(ProtocolError::Protocol(
            "FedAuthToken packet too short".to_string(),
        ));
    }

    let total_length =
        u32::from_le_bytes(packet_data[0..4].try_into().expect("slice with known size")) as usize;
    let token_length =
        u32::from_le_bytes(packet_data[4..8].try_into().expect("slice with known size")) as usize;

    if total_length + size_of::<u32>() != packet_data.len() {
        return Err(ProtocolError::Protocol(format!(
            "FedAuthToken payload length mismatch: declared {total_length}, actual {}",
            packet_data.len()
        )));
    }

    if total_length != token_length + size_of::<u32>() {
        return Err(ProtocolError::Protocol(format!(
            "FedAuthToken inner length mismatch: declared {token_length} token bytes inside {total_length} byte payload"
        )));
    }

    Ok(packet_data[8..].to_vec())
}

/// Build a TabularResult packet containing a FedAuth challenge.
pub fn build_fedauth_challenge_response(sts_url: &str, spn: &str) -> BytesMut {
    let mut response = build_feature_ext_ack_fedauth();
    response.extend_from_slice(&build_fedauth_info_token(sts_url, spn));
    frame_message(PacketType::TabularResult, response)
}

fn build_fedauth_info_token(sts_url: &str, spn: &str) -> BytesMut {
    let options = [(0x01_u8, sts_url), (0x02_u8, spn)];
    let mut token_data = BytesMut::new();
    token_data.put_u8(TokenType::FedAuthInfo as u8);

    let option_headers_len = options.len() * 9;
    let encoded_values: Vec<Vec<u8>> = options
        .iter()
        .map(|(_, value)| {
            value
                .encode_utf16()
                .flat_map(|unit| unit.to_le_bytes())
                .collect::<Vec<u8>>()
        })
        .collect();
    let string_bytes_len: usize = encoded_values.iter().map(Vec::len).sum();
    let payload_len = size_of::<u32>() + option_headers_len + string_bytes_len;

    token_data.put_i32_le(i32::try_from(payload_len).expect("FedAuthInfo payload exceeds i32"));
    token_data.put_u32_le(u32::try_from(options.len()).expect("FedAuthInfo option count"));

    let mut current_offset =
        u32::try_from(size_of::<u32>() + option_headers_len).expect("FedAuthInfo offset");
    for ((option_id, _), encoded) in options.iter().zip(encoded_values.iter()) {
        let encoded_len = u32::try_from(encoded.len()).expect("FedAuthInfo option exceeds u32");
        token_data.put_u8(*option_id);
        token_data.put_u32_le(encoded_len);
        token_data.put_u32_le(current_offset);
        current_offset = current_offset
            .checked_add(encoded_len)
            .expect("FedAuthInfo offset overflow");
    }

    for encoded in encoded_values {
        token_data.extend_from_slice(&encoded);
    }

    token_data
}

/// Build a LoginAck token response with EnvChange for collation
pub fn build_login_ack() -> BytesMut {
    build_login_ack_with_version(0x74000004, 16)
}

/// Build a LoginAck token response with explicit TDS version and server major version.
pub fn build_login_ack_with_version(tds_version: u32, server_major_version: u8) -> BytesMut {
    build_login_ack_with_version_and_collation(tds_version, server_major_version, DEFAULT_COLLATION)
}

/// [`build_login_ack`] with `collation`, five TDS collation bytes, as the
/// database collation the login reports.
pub fn build_login_ack_with_collation(collation: [u8; 5]) -> BytesMut {
    build_login_ack_with_version_and_collation(0x74000004, 16, collation)
}

pub(crate) fn build_login_ack_with_version_and_collation(
    tds_version: u32,
    server_major_version: u8,
    collation: [u8; 5],
) -> BytesMut {
    let mut token_data = BytesMut::new();

    // LoginAck token (0xAD)
    token_data.put_u8(TokenType::LoginAck as u8);

    // Calculate token length (we'll update this) - USHORT in little-endian
    let length_pos = token_data.len();
    token_data.put_u16_le(0); // Placeholder for length

    // Interface (SQL Server)
    token_data.put_u8(0x01);

    // TDS version - sent as big-endian (network byte order)
    token_data.put_u32(tds_version);

    // Program name: "MockTdsServer"
    let prog_name = "MockTdsServer";
    token_data.put_u8(prog_name.len() as u8);
    for ch in prog_name.encode_utf16() {
        token_data.put_u16_le(ch);
    }

    // Server version
    token_data.put_u8(server_major_version); // Major
    token_data.put_u8(0); // Minor
    token_data.put_u16_le(0); // Build (little-endian)

    // Update the length field (little-endian)
    let token_length = (token_data.len() - length_pos - 2) as u16;
    token_data[length_pos] = (token_length & 0xFF) as u8;
    token_data[length_pos + 1] = ((token_length >> 8) & 0xFF) as u8;

    // Add EnvChange token for collation (0xE3)
    token_data.put_u8(TokenType::EnvChange as u8);

    // EnvChange token length (little-endian)
    let env_length_pos = token_data.len();
    token_data.put_u16_le(0); // Placeholder

    // Type: SQL_COLLATION (7)
    token_data.put_u8(7);

    // New value length: 5 bytes for collation
    token_data.put_u8(5);
    token_data.put_slice(&collation);

    // Old value length: 0 (no old value)
    token_data.put_u8(0);

    // Update EnvChange length (little-endian)
    let env_token_length = (token_data.len() - env_length_pos - 2) as u16;
    token_data[env_length_pos] = (env_token_length & 0xFF) as u8;
    token_data[env_length_pos + 1] = ((env_token_length >> 8) & 0xFF) as u8;

    token_data.extend_from_slice(&build_database_envchange_token("master"));

    // Add EnvChange token for packet size (0xE3)
    token_data.put_u8(TokenType::EnvChange as u8);

    // EnvChange token length (little-endian)
    let ps_env_length_pos = token_data.len();
    token_data.put_u16_le(0); // Placeholder

    // Type: PACKETSIZE (4)
    token_data.put_u8(4);

    // New packet size: "4096" (as string in UTF-16LE)
    let new_packet_size_str = "4096";
    token_data.put_u8(new_packet_size_str.len() as u8);
    for ch in new_packet_size_str.encode_utf16() {
        token_data.put_u16_le(ch);
    }

    // Old packet size: "4096" (as string in UTF-16LE)
    let old_packet_size_str = "4096";
    token_data.put_u8(old_packet_size_str.len() as u8);
    for ch in old_packet_size_str.encode_utf16() {
        token_data.put_u16_le(ch);
    }

    // Update EnvChange length (little-endian)
    let ps_env_token_length = (token_data.len() - ps_env_length_pos - 2) as u16;
    token_data[ps_env_length_pos] = (ps_env_token_length & 0xFF) as u8;
    token_data[ps_env_length_pos + 1] = ((ps_env_token_length >> 8) & 0xFF) as u8;

    token_data
}

/// Build a DONE token with explicit status flags (MS-TDS `DONE_STATUS`) and
/// row count. The lower-level primitive behind [`build_done_token`] (which
/// always passes `DONE_FINAL`) and [`build_attention_ack_packet`] (which needs
/// `DONE_ATTN` instead).
pub(crate) fn build_done_token_with_status(status: u16, row_count: u64) -> BytesMut {
    // CurCmd: SELECT (0xC1)
    build_done_token_for_command(status, 0x00C1, row_count)
}

/// A DONE token (MS-TDS 2.2.7.6) for the statement whose token is `cur_cmd`.
fn build_done_token_for_command(status: u16, cur_cmd: u16, row_count: u64) -> BytesMut {
    build_done_family_token(TokenType::Done, status, cur_cmd, row_count)
}

/// A DONE, DONEINPROC or DONEPROC token (MS-TDS 2.2.7.6-2.2.7.8), which share
/// one layout.
fn build_done_family_token(
    token: TokenType,
    status: u16,
    cur_cmd: u16,
    row_count: u64,
) -> BytesMut {
    let mut token_data = BytesMut::new();
    token_data.put_u8(token as u8);
    token_data.put_u16_le(status);
    token_data.put_u16_le(cur_cmd);
    token_data.put_u64_le(row_count);
    token_data
}

/// The whole answer to a DML batch: no result set, only a final DONE with
/// `DONE_COUNT` (0x0010, MS-TDS 2.2.7.6) reporting `rows` rows updated, under
/// SQL Server's UPDATE statement token (`CurCmd` 0xC5).
pub fn build_update_count_response(rows: u64) -> BytesMut {
    frame_message(
        PacketType::TabularResult,
        build_done_token_for_command(0x0010, 0x00C5, rows),
    )
}

/// Build a DONE token
pub fn build_done_token(row_count: u64) -> BytesMut {
    build_done_token_with_status(0x0000, row_count) // DONE_FINAL
}

/// Build the full packet answering an `Attention` (0x06) request: a DONE
/// token carrying the DONE_ATTN flag (0x0020), matching real SQL Server's
/// acknowledgment that it stopped processing the cancelled request.
pub fn build_attention_ack_packet() -> BytesMut {
    build_attention_ack_packet_from(1)
}

/// [`build_attention_ack_packet`], numbered from `first_id` to continue a
/// response that has already flushed non-EOM packet(s).
pub(crate) fn build_attention_ack_packet_from(first_id: u8) -> BytesMut {
    let response = build_done_token_with_status(0x0020, 0); // DONE_ATTN
    frame_packets(PacketType::TabularResult, &response, first_id, true).0
}

/// Transaction Manager request types (MS-TDS SQLTransactionManagerRequest).
pub const TM_BEGIN_XACT: u16 = 5;
pub const TM_COMMIT_XACT: u16 = 7;
pub const TM_ROLLBACK_XACT: u16 = 8;
pub const TM_SAVE_XACT: u16 = 9;

/// Parse the RequestType field from a TransactionManager (0x0E) packet body.
///
/// The body begins with an ALL_HEADERS block (a u32 little-endian total length
/// followed by that many bytes of headers), after which comes the u16
/// little-endian RequestType. Returns `None` if the body is too short.
pub fn parse_transaction_manager_request(packet_body: &[u8]) -> Option<u16> {
    if packet_body.len() < 4 {
        return None;
    }

    let all_headers_len = u32::from_le_bytes([
        packet_body[0],
        packet_body[1],
        packet_body[2],
        packet_body[3],
    ]) as usize;

    // RequestType is a u16 immediately after the ALL_HEADERS block (MS-TDS 2.2.5.3 / 2.2.6.9).
    let req_end = all_headers_len.checked_add(2)?;
    if all_headers_len < 4 || packet_body.len() < req_end {
        return None;
    }

    Some(u16::from_le_bytes([
        packet_body[all_headers_len],
        packet_body[all_headers_len + 1],
    ]))
}

/// Build the token stream (EnvChange + Done) that answers a TransactionManager
/// request. Begin/commit/rollback requests get a matching transaction EnvChange
/// so the client's connection setup can complete; any other request just gets a
/// Done token. The returned bytes are the raw tokens and still need to be
/// wrapped in a TabularResult packet by the caller.
pub fn build_transaction_manager_response(request_type: u16) -> BytesMut {
    build_transaction_manager_response_for(request_type, false)
}

/// Descriptor of the transaction a commit or rollback with `fBeginXact` begins.
pub const BEGIN_NEXT_XACT_DESCRIPTOR: u64 = 2;

/// `fBeginXact` (MS-TDS 2.2.6.9).
pub const TM_BEGIN_NEW_XACT: u8 = 0x01;

/// The `XACT_FLAGS` byte of a commit or rollback request; `None` otherwise.
pub fn parse_transaction_manager_flags(packet_body: &[u8]) -> Option<u8> {
    let request_type = parse_transaction_manager_request(packet_body)?;
    if request_type != TM_COMMIT_XACT && request_type != TM_ROLLBACK_XACT {
        return None;
    }
    let (_, end) = transaction_manager_name(packet_body)?;
    packet_body.get(end).copied()
}

/// The B_VARBYTE at `at` and the offset past it.
fn b_varbyte(body: &[u8], at: usize) -> Option<(&[u8], usize)> {
    let end = at + 1 + usize::from(*body.get(at)?);
    Some((body.get(at + 1..end)?, end))
}

/// Where a transaction manager request's RequestPayload starts (MS-TDS 2.2.6.9).
fn transaction_manager_payload_at(packet_body: &[u8]) -> Option<usize> {
    let all_headers_len = u32::from_le_bytes(packet_body.get(..4)?.try_into().ok()?) as usize;
    all_headers_len.checked_add(2)
}

/// A commit or rollback's `XACT_NAME`, or a save's `XACT_SAVEPOINT_NAME`, and the
/// offset past it (MS-TDS 2.2.6.9).
fn transaction_manager_name(packet_body: &[u8]) -> Option<(&[u8], usize)> {
    b_varbyte(packet_body, transaction_manager_payload_at(packet_body)?)
}

/// The `BEGIN_XACT_NAME` of a BEGIN, or of a commit or rollback with `fBeginXact`,
/// which may omit it (MS-TDS 2.2.6.9).
fn begun_transaction_name(request_type: u16, packet_body: &[u8]) -> &[u8] {
    let at = if request_type == TM_BEGIN_XACT {
        transaction_manager_payload_at(packet_body).map(|at| at + 1)
    } else {
        transaction_manager_name(packet_body).map(|(_, end)| end + 2)
    };
    at.and_then(|at| b_varbyte(packet_body, at))
        .map_or(&[], |(name, _)| name)
}

/// [`build_transaction_manager_response`]; with `begin_next`, a commit or
/// rollback is followed by a begin EnvChange for [`BEGIN_NEXT_XACT_DESCRIPTOR`].
pub fn build_transaction_manager_response_for(request_type: u16, begin_next: bool) -> BytesMut {
    let mut tokens = BytesMut::new();

    // Fixed 8-byte transaction descriptor handed to the client. Any non-zero
    // value works for the mock; the client only echoes it back in the
    // ALL_HEADERS of subsequent requests.
    const XACT_DESCRIPTOR: [u8; 8] = [1, 0, 0, 0, 0, 0, 0, 0];

    // EnvChange transaction sub-types.
    let env_type = match request_type {
        TM_BEGIN_XACT => Some(8u8),     // Begin Transaction
        TM_COMMIT_XACT => Some(9u8),    // Commit Transaction
        TM_ROLLBACK_XACT => Some(10u8), // Rollback Transaction
        _ => None,
    };

    if let Some(env_type) = env_type {
        // Build the EnvChange payload first so we can prefix its length.
        let mut payload = BytesMut::new();
        payload.put_u8(env_type);
        if env_type == 8 {
            // Begin: NewValue = descriptor, OldValue = empty.
            payload.put_u8(XACT_DESCRIPTOR.len() as u8);
            payload.put_slice(&XACT_DESCRIPTOR);
            payload.put_u8(0);
        } else {
            // Commit/Rollback: NewValue = empty, OldValue = descriptor.
            payload.put_u8(0);
            payload.put_u8(XACT_DESCRIPTOR.len() as u8);
            payload.put_slice(&XACT_DESCRIPTOR);
        }

        tokens.put_u8(TokenType::EnvChange as u8);
        tokens.put_u16_le(payload.len() as u16);
        tokens.extend_from_slice(&payload);

        if begin_next && env_type != 8 {
            let descriptor = BEGIN_NEXT_XACT_DESCRIPTOR.to_le_bytes();
            let mut payload = BytesMut::new();
            payload.put_u8(8);
            payload.put_u8(descriptor.len() as u8);
            payload.put_slice(&descriptor);
            payload.put_u8(0);
            tokens.put_u8(TokenType::EnvChange as u8);
            tokens.put_u16_le(payload.len() as u16);
            tokens.extend_from_slice(&payload);
        }
    }

    tokens.extend_from_slice(&build_transaction_manager_done(0));
    tokens
}

/// `CurCmd` of every `DONE` answering a transaction manager request, success or
/// error, as SQL Server 2025 sends it (MS-TDS 2.2.6.9 and 2.2.7.6;
/// `docs/protocols/spec-ambiguities.md`).
const TM_DONE_CUR_CMD: u16 = 0x00FD;

fn build_transaction_manager_done(status: u16) -> BytesMut {
    build_done_token_for_command(status, TM_DONE_CUR_CMD, 0)
}

/// An ERROR token and the `DONE_ERROR` that ends a refused transaction manager
/// request, with the rollback ENVCHANGE where `rollback` puts it.
fn build_transaction_manager_error_tokens(
    error: &crate::query_response::TerminalError,
    state: u8,
    rollback: Rollback,
) -> BytesMut {
    let envchange = || {
        let mut tokens = build_transaction_manager_response_for(TM_ROLLBACK_XACT, false);
        tokens.split_to(tokens.len() - build_done_token(0).len())
    };
    let mut tokens = BytesMut::new();
    if rollback == Rollback::BeforeError {
        tokens.extend_from_slice(&envchange());
    }
    tokens.extend_from_slice(&build_error_token_with_state(
        error.number,
        state,
        error.severity,
        &error.message,
    ));
    if rollback == Rollback::AfterError {
        tokens.extend_from_slice(&envchange());
    }
    tokens.extend_from_slice(&build_transaction_manager_done(DONE_ERROR));
    tokens
}

/// Build an INFO token (0xAB) matching the TDS wire format.
///
/// Wire layout (all integers little-endian):
///   0xAB | u16 length | u32 number | u8 state | u8 severity
///   | US_VARCHAR message | B_VARCHAR server_name | B_VARCHAR proc_name | u32 line_number
///
/// US_VARCHAR: u16 char-count prefix + UTF-16LE data
/// B_VARCHAR:  u8  char-count prefix + UTF-16LE data
pub fn build_info_token(info: &crate::query_response::InfoMessage) -> BytesMut {
    let mut buf = BytesMut::new();

    buf.put_u8(TokenType::Info as u8);
    let length_pos = buf.len();
    buf.put_u16_le(0); // placeholder for token length

    buf.put_u32_le(info.number);
    buf.put_u8(info.state);
    buf.put_u8(info.severity);

    put_us_varchar(&mut buf, &info.message, "INFO message");
    put_b_varchar(&mut buf, &info.server_name, "INFO server_name");
    put_b_varchar(&mut buf, &info.proc_name, "INFO proc_name");

    buf.put_u32_le(info.line_number);

    let token_len = checked_token_u16_len(buf.len() - length_pos - 2, "INFO");
    let mut length_bytes = &mut buf[length_pos..length_pos + 2];
    length_bytes.put_u16_le(token_len);

    buf
}

fn build_error_token(number: u32, severity: u8, message: &str) -> BytesMut {
    build_error_token_with_state(number, 1, severity, message)
}

fn build_error_token_with_state(number: u32, state: u8, severity: u8, message: &str) -> BytesMut {
    let mut buf = BytesMut::new();

    buf.put_u8(TokenType::Error as u8);
    let length_pos = buf.len();
    buf.put_u16_le(0); // placeholder for token length

    buf.put_u32_le(number);
    buf.put_u8(state);
    buf.put_u8(severity);

    put_us_varchar(&mut buf, message, "ERROR message");

    buf.put_u8(0); // server name (empty)
    buf.put_u8(0); // procedure name (empty)
    buf.put_u32_le(1); // line number

    let token_length = checked_token_u16_len(buf.len() - length_pos - 2, "ERROR");
    let mut length_bytes = &mut buf[length_pos..length_pos + 2];
    length_bytes.put_u16_le(token_length);

    buf
}

fn build_leading_error_tokens_with_done(
    error: &crate::query_response::LeadingError,
    done: TokenType,
) -> BytesMut {
    let mut buf = build_error_token(error.number, error.severity, &error.message);

    // DONE / DONEINPROC with DONE_MORE (0x01) | DONE_ERROR (0x02): the batch or procedure continues.
    buf.extend_from_slice(&build_done_family_token(
        done,
        DONE_MORE | DONE_ERROR,
        0x00C1,
        0,
    ));

    buf
}

/// Build a raw ERROR token (0xAA) followed by a DONE token carrying the MORE
/// and ERROR flags. Models a statement-scoped error inside a multi-statement
/// batch: the batch is not aborted, so the server keeps streaming afterward.
/// The returned bytes are raw tokens (no packet wrapper).
pub fn build_leading_error_tokens(error: &crate::query_response::LeadingError) -> BytesMut {
    build_leading_error_tokens_with_done(error, TokenType::Done)
}

const COMMIT_WITHOUT_TRANSACTION_MESSAGE: &str =
    "The COMMIT TRANSACTION request has no corresponding BEGIN TRANSACTION.";

/// Tokens SQL Server answers a COMMIT with when no transaction is active
/// (error 3902, state 3, class 16; docs/protocols/spec-ambiguities.md).
pub fn build_commit_without_transaction_tokens() -> BytesMut {
    build_transaction_manager_error_tokens(
        &crate::query_response::TerminalError::new(3902, 16, COMMIT_WITHOUT_TRANSACTION_MESSAGE),
        3,
        Rollback::None,
    )
}

/// Prefixes a transaction manager response's `tokens` with INFO tokens.
pub fn prepend_info_tokens(
    info: &[crate::query_response::InfoMessage],
    tokens: BytesMut,
) -> BytesMut {
    if info.is_empty() {
        return tokens;
    }
    let mut prefixed = BytesMut::new();
    for message in info {
        prefixed.extend_from_slice(&build_info_token(message));
    }
    prefixed.extend_from_slice(&tokens);
    prefixed
}

/// A transaction manager response (MS-TDS 2.2.6.9) as the registered `TM_*`
/// keys shape it.
pub(crate) struct TransactionManagerAnswer {
    /// How long the request's delay key holds the response back.
    pub(crate) delay: Option<Duration>,
    /// [`TM_INFO_KEY`]'s INFO tokens, then the outcome's.
    pub(crate) tokens: BytesMut,
    /// How long [`TM_BEGIN_COMPLETION_DELAY_KEY`] holds back a BEGIN's final
    /// DONE after the rest of its response.
    pub(crate) completion_delay: Option<Duration>,
}

/// How the mock answers a transaction manager request.
pub(crate) enum TmAnswer {
    /// Do what the request asks (MS-TDS 2.2.6.9).
    Run,
    /// Roll back to a savepoint: the transaction continues, so no ENVCHANGE.
    ToSavepoint,
    /// Fail with `error` in `state`, sending the rollback ENVCHANGE where
    /// `rollback` says.
    Fail {
        error: TerminalError,
        state: u8,
        rollback: Rollback,
    },
}

/// Whether a refused transaction manager request also ended the transaction,
/// and whether SQL Server 2025 sent its rollback ENVCHANGE before or after the
/// ERROR (docs/protocols/spec-ambiguities.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rollback {
    None,
    BeforeError,
    AfterError,
}

impl TmAnswer {
    fn fail(number: u32, state: u8, message: impl Into<String>, rollback: Rollback) -> Self {
        Self::Fail {
            error: TerminalError::new(number, 16, message),
            state,
            rollback,
        }
    }
}

/// UTF-16LE `name` as text.
fn utf16_name(name: &[u8]) -> String {
    let units: Vec<u16> = name
        .as_chunks::<2>()
        .0
        .iter()
        .map(|unit| u16::from_le_bytes(*unit))
        .collect();
    String::from_utf16_lossy(&units)
}

/// What a `TM_ROLLBACK_XACT` name can refer to on one connection, and the
/// transaction outcomes SQL Server 2025 gives TM requests
/// (docs/protocols/spec-ambiguities.md, MS-TDS 2.2.5.3.2 and 2.2.6.9). Only names
/// set by TM requests are known: the mock runs no `SAVE TRAN` or `BEGIN TRAN` text.
#[derive(Debug, Default)]
pub(crate) struct TransactionNames {
    /// The `BEGIN_XACT_NAME` that began the transaction, matched exactly.
    transaction: Vec<u8>,
    /// Savepoint names, lowercased because they match case-insensitively.
    savepoints: Vec<String>,
}

impl TransactionNames {
    /// How to answer `packet_body`, a request of `request_type`, given whether
    /// another MARS session has a `pending` request or unsent output and any
    /// injected error registered in `registry` (`TM_COMMIT_ERROR_KEY`); tracks
    /// the names the answer leaves without mutating state on refused requests
    /// that emit no rollback `ENVCHANGE`.
    pub(crate) fn decide(
        &mut self,
        registry: &QueryRegistry,
        request_type: u16,
        packet_body: &[u8],
        pending: bool,
    ) -> TmAnswer {
        let name = transaction_manager_name(packet_body).map_or(&[][..], |(name, _)| name);
        let begin_next = parse_transaction_manager_flags(packet_body)
            .is_some_and(|flags| flags & TM_BEGIN_NEW_XACT != 0);
        let named_rollback = request_type == TM_ROLLBACK_XACT && !name.is_empty();
        let key = utf16_name(name).to_lowercase();
        // The latest savepoint of that name wins over the transaction's own name.
        let savepoint = self
            .savepoints
            .iter()
            .rposition(|saved| named_rollback && *saved == key);
        if named_rollback && savepoint.is_none() && name != self.transaction {
            let name = utf16_name(name);
            return TmAnswer::fail(
                6401,
                1,
                format!(
                    "Cannot roll back {name}. No transaction or savepoint of that name was found."
                ),
                Rollback::None,
            );
        }
        if pending
            && request_type == TM_BEGIN_XACT
            && parse_transaction_descriptor_header(packet_body).is_some_and(|(d, _)| d == 0)
        {
            return TmAnswer::fail(
                3988,
                1,
                "New transaction is not allowed because there are other threads running in the \
                 session.",
                Rollback::None,
            );
        }
        if request_type == TM_COMMIT_XACT && registry.get(TM_COMMIT_ERROR_KEY).is_some() {
            // Injected error 3902: no transaction is active, so SQL Server
            // answers 3902 (state 3) even beside pending MARS output, without
            // ENVCHANGE 10 or installing any fBeginXact restart name
            // (docs/protocols/spec-ambiguities.md).
            return TmAnswer::fail(3902, 3, COMMIT_WITHOUT_TRANSACTION_MESSAGE, Rollback::None);
        }
        // State 1 for COMMIT, 2 for SAVE and 3 for a savepoint rollback.
        let state = match request_type {
            TM_COMMIT_XACT => Some(1),
            TM_SAVE_XACT => Some(2),
            _ => savepoint.map(|_| 3),
        };
        let ended = if let Some(state) = state.filter(|_| pending) {
            TmAnswer::fail(
                3981,
                state,
                "The transaction operation cannot be performed because there are pending \
                 requests working on this transaction.",
                Rollback::AfterError,
            )
        } else if pending && request_type == TM_ROLLBACK_XACT && begin_next {
            // The rollback happens; the new transaction is refused.
            TmAnswer::fail(
                3988,
                1,
                "New transaction is not allowed because there are other threads running in the \
                 session.",
                Rollback::BeforeError,
            )
        } else if let Some(at) = savepoint {
            if !begin_next {
                self.savepoints.truncate(at);
                return TmAnswer::ToSavepoint;
            }
            // MS-TDS 2.2.6.9 says fBeginXact is ignored here; SQL Server fails the
            // request and ends the transaction (docs/protocols/spec-ambiguities.md).
            TmAnswer::fail(
                3978,
                1,
                "Beginning a new transaction after rollback to save point is not allowed.",
                Rollback::AfterError,
            )
        } else {
            match request_type {
                TM_SAVE_XACT => self.savepoints.push(key),
                TM_BEGIN_XACT | TM_COMMIT_XACT | TM_ROLLBACK_XACT => {
                    self.savepoints.clear();
                    self.transaction = if request_type == TM_BEGIN_XACT || begin_next {
                        begun_transaction_name(request_type, packet_body).to_vec()
                    } else {
                        Vec::new()
                    };
                }
                _ => {}
            }
            return TmAnswer::Run;
        };
        *self = Self::default();
        ended
    }
}

/// Answers a transaction manager request as `how` says. Every outcome takes its
/// delay and [`TM_INFO_KEY`]'s INFO from `registry`, as those keys promise for
/// failures too.
pub(crate) fn answer_transaction_manager_request(
    registry: &QueryRegistry,
    request_type: u16,
    flags: Option<u8>,
    how: &TmAnswer,
) -> TransactionManagerAnswer {
    let delay_key = match request_type {
        TM_BEGIN_XACT => Some(TM_BEGIN_DELAY_KEY),
        TM_COMMIT_XACT => Some(TM_COMMIT_DELAY_KEY),
        TM_ROLLBACK_XACT => Some(TM_ROLLBACK_DELAY_KEY),
        _ => None,
    };
    let delay = delay_key
        .and_then(|key| registry.get(key))
        .and_then(|response| response.delay);
    let outcome = match how {
        TmAnswer::Fail {
            error,
            state,
            rollback,
        } => build_transaction_manager_error_tokens(error, *state, *rollback),
        TmAnswer::ToSavepoint => build_transaction_manager_done(0),
        TmAnswer::Run => build_transaction_manager_response_for(
            request_type,
            flags.is_some_and(|flags| flags & TM_BEGIN_NEW_XACT != 0),
        ),
    };
    let tokens = match registry.get(TM_INFO_KEY) {
        Some(info) => prepend_info_tokens(&info.info_tokens, outcome),
        None => outcome,
    };
    // A refused BEGIN begins nothing, so it has no ENVCHANGE to send early.
    let completion_delay = (request_type == TM_BEGIN_XACT && matches!(how, TmAnswer::Run))
        .then(|| registry.get(TM_BEGIN_COMPLETION_DELAY_KEY))
        .flatten()
        .and_then(|response| response.delay);
    TransactionManagerAnswer {
        delay,
        tokens,
        completion_delay,
    }
}

/// Build a raw ERROR token (0xAA) followed by a DONE token carrying only the
/// ERROR flag. Models a statement that fails outright — no MORE flag, no
/// further result set — e.g. SQL Server error 1222 on a lock-timed-out
/// `SELECT`. The returned bytes are raw tokens (no packet wrapper).
pub fn build_terminal_error_tokens(error: &crate::query_response::TerminalError) -> BytesMut {
    let mut buf = build_error_token(error.number, error.severity, &error.message);

    // DONE with DONE_ERROR (0x02) only: the batch ends here, no MORE.
    buf.extend_from_slice(&build_done_family_token(
        TokenType::Done,
        DONE_ERROR,
        0x00C1,
        0,
    ));

    buf
}

/// Build a query result from a QueryResponse
pub fn build_query_result(response: &crate::query_response::QueryResponse) -> BytesMut {
    build_query_result_with_trailing_info(response, &[])
}

/// Build a query result whose `trailing_info` tokens follow the last row,
/// before the terminal DONE — where SQL Server reports an aggregate warning.
pub fn build_query_result_with_trailing_info(
    response: &crate::query_response::QueryResponse,
    trailing_info: &[crate::query_response::InfoMessage],
) -> BytesMut {
    build_query_result_with_extras(response, &[], trailing_info)
}

/// Build a query result with optional raw `data_classification` token bytes
/// sent right after ColMetadata (where SQL Server sends `0xA3`) and
/// `trailing_info` tokens after the last row.
pub fn build_query_result_with_extras(
    response: &crate::query_response::QueryResponse,
    data_classification: &[u8],
    trailing_info: &[crate::query_response::InfoMessage],
) -> BytesMut {
    build_query_results(response, data_classification, &[], trailing_info)
}

/// Build a response of one or more result sets. `response` and its
/// `data_classification` bytes form the first set; each of `following` comes
/// after it, every DONE but the last carrying `DONE_MORE`. `trailing_info`
/// follows the last set's rows.
///
/// Only the first set's `leading_error` is honoured. A set with
/// `terminal_error` emits its `info_tokens`, the ERROR token, `trailing_info`
/// and a `DONE` carrying `DONE_ERROR`, and ends the response.
pub fn build_query_results(
    response: &crate::query_response::QueryResponse,
    data_classification: &[u8],
    following: &[crate::query_response::ResultSetResponse],
    trailing_info: &[crate::query_response::InfoMessage],
) -> BytesMut {
    let mut result = BytesMut::new();
    append_result_sets(
        &mut result,
        response,
        data_classification,
        following,
        trailing_info,
        TokenType::Done,
        false,
    );
    frame_message(PacketType::TabularResult, result)
}

/// The answer to `sp_prepexec` or `sp_execute` running `response`
/// (MS-TDS 2.2.2.5-2.2.2.7): its result sets as [`build_query_results`] sends
/// them but each closed by DONEINPROC, then the procedure's RETURNSTATUS,
/// `sp_prepexec`'s output handle when `handle` is given, and DONEPROC. The
/// handle is unnamed, as SQL Server echoes the unnamed `@handle` that
/// `mssql-tds` sends. A terminal error in any set is the last set sent, closing with
/// `DONEINPROC` before `RETURNSTATUS` and `DONEPROC` carrying `DONE_ERROR`
/// (`MS-TDS 2.2.7.8`).
pub fn build_procedure_results(
    response: &crate::query_response::QueryResponse,
    data_classification: &[u8],
    following: &[crate::query_response::ResultSetResponse],
    trailing_info: &[crate::query_response::InfoMessage],
    handle: Option<i32>,
) -> BytesMut {
    let handle = handle.map(|handle| (&[0][..], handle));
    build_procedure_results_with_handle(
        response,
        data_classification,
        following,
        trailing_info,
        handle,
    )
}

/// [`build_procedure_results`] with the handle under the request's B_VARCHAR name.
pub(crate) fn build_procedure_results_with_handle(
    response: &crate::query_response::QueryResponse,
    data_classification: &[u8],
    following: &[crate::query_response::ResultSetResponse],
    trailing_info: &[crate::query_response::InfoMessage],
    handle: Option<(&[u8], i32)>,
) -> BytesMut {
    let mut result = BytesMut::new();
    let ended_with_error = append_result_sets(
        &mut result,
        response,
        data_classification,
        following,
        trailing_info,
        TokenType::DoneInProc,
        true,
    );
    result.extend_from_slice(&build_return_status_token(0));
    if let Some((name, handle)) = handle {
        append_handle(&mut result, name, Some(handle));
    }
    finish_procedure(result, ended_with_error)
}

/// The answer to a procedure that returns no rows, such as `sp_unprepare`.
pub fn build_procedure_done_response() -> BytesMut {
    finish_procedure(build_return_status_token(0), false)
}

/// Describes columns without executing the statement or emitting rows.
/// `status` is 8182 for several result sets. See `docs/protocols/spec-ambiguities.md` (MS-TDS 2.2.6.6).
pub(crate) fn build_procedure_prepare_response(
    columns: &[ColumnDefinition],
    status: i32,
    name: &[u8],
    handle: i32,
) -> BytesMut {
    let mut result = BytesMut::new();
    if !columns.is_empty() {
        append_column_metadata(&mut result, columns);
        result.extend_from_slice(&build_done_family_token(
            TokenType::DoneInProc,
            DONE_MORE | 0x0010, // DONE_COUNT: zero rows (MS-TDS 2.2.7.7).
            0x00C1,
            0,
        ));
    }
    result.extend_from_slice(&build_return_status_token(status));
    append_handle(&mut result, name, Some(handle));
    finish_procedure(result, false)
}

/// Error 214 returns a NULL handle (MS-TDS 2.2.6.6 in `docs/protocols/spec-ambiguities.md`).
pub(crate) fn build_procedure_error_done_response(
    number: u16,
    state: u8,
    message: &str,
    null_handle: Option<&[u8]>,
) -> BytesMut {
    let mut result = build_error_token_with_state(number.into(), state, 16, message);
    if let Some(name) = null_handle {
        result.extend_from_slice(&build_return_status_token(number.into()));
        append_handle(&mut result, name, None);
    }
    finish_procedure(result, true)
}

/// The answer to a request the mock has nothing registered for: a lone DONE.
pub fn build_done_response() -> BytesMut {
    frame_message(PacketType::TabularResult, build_done_token(0))
}

/// DONEPROC under `CurCmd` 0xE0 (MS-TDS 2.2.7.8 and 4.9).
fn finish_procedure(mut result: BytesMut, has_error: bool) -> BytesMut {
    let status = if has_error { DONE_ERROR } else { 0x0000 };
    result.extend_from_slice(&build_done_family_token(
        TokenType::DoneProc,
        status,
        0x00E0,
        0,
    ));
    frame_message(PacketType::TabularResult, result)
}

/// Appends `response`'s result set, preceded by its leading error, and each of
/// `following` up to the first set with a terminal error: that error ends the
/// batch, so its set takes `trailing_info` and nothing follows it. Every set
/// is closed by `done`, which carries `DONE_MORE` unless it closes the last
/// set and `more_after_last` is false. Returns `true` if a terminal error
/// ended the response.
fn append_result_sets(
    result: &mut BytesMut,
    response: &crate::query_response::QueryResponse,
    data_classification: &[u8],
    following: &[crate::query_response::ResultSetResponse],
    trailing_info: &[crate::query_response::InfoMessage],
    done: TokenType,
    more_after_last: bool,
) -> bool {
    // A statement-scoped error preceding the result set: emit the ERROR token
    // and its completion token (DONE or DONEINPROC, carrying MORE | ERROR)
    // before the ColMetadata so the row set still streams. A terminal error
    // takes precedence over it.
    if let Some(leading_error) = &response.leading_error
        && response.terminal_error.is_none()
    {
        result.extend_from_slice(&build_leading_error_tokens_with_done(leading_error, done));
    }

    let sets = std::iter::once((response, data_classification)).chain(
        following
            .iter()
            .map(|set| (&set.response, set.data_classification.as_slice())),
    );
    let terminal = sets
        .clone()
        .position(|(set, _)| set.terminal_error.is_some());
    let last = terminal.unwrap_or(following.len());
    for (index, (set, data_classification)) in sets.take(last + 1).enumerate() {
        let is_last = index == last;
        append_result_set(
            result,
            set,
            data_classification,
            if is_last { trailing_info } else { &[] },
            !is_last || more_after_last,
            done,
        );
    }
    terminal.is_some()
}

/// RETURNSTATUS (MS-TDS 2.2.7.18).
fn build_return_status_token(status: i32) -> BytesMut {
    let mut token = BytesMut::with_capacity(5);
    token.put_u8(TokenType::ReturnStatus as u8);
    token.put_i32_le(status);
    token
}

/// INTN's TYPE_INFO type (MS-TDS 2.2.5.4.3), the nullable INT of every handle.
pub(crate) const INTN: u8 = 0x26;

/// MS-TDS 2.2.7.19: `sp_prepare` and `sp_prepexec` echo the request's B_VARCHAR,
/// even when unnamed, with flags 0 (docs/protocols/spec-ambiguities.md).
fn append_handle(token: &mut BytesMut, name: &[u8], value: Option<i32>) {
    token.put_u8(TokenType::ReturnValue as u8);
    token.put_u16_le(0);
    token.put_slice(name);
    token.put_u8(0x01); // Status: an output parameter.
    token.put_u32_le(0); // UserType
    token.put_u16_le(0); // Flags
    token.put_u8(INTN);
    token.put_u8(4); // TYPE_INFO: maximum length
    if let Some(value) = value {
        token.put_u8(4);
        token.put_i32_le(value);
    } else {
        token.put_u8(0);
    }
}

fn append_column_metadata(result: &mut BytesMut, columns: &[ColumnDefinition]) {
    result.put_u8(TokenType::ColMetadata as u8);
    // MS-TDS 2.2.7.4 reserves 0xFFFF for NoMetaData.
    let col_count = u16::try_from(columns.len())
        .ok()
        .filter(|&n| n != u16::MAX)
        .expect("ColMetadata column count must be below 0xFFFF");
    result.put_u16_le(col_count); // Column count

    // Serialize each column
    for col in columns {
        result.put_u32_le(0); // UserType
        // MS-TDS 2.2.5.4.2-2.2.5.4.3 and 2.2.7.4: SQL Server sends INTN (0x26) only
        // for nullable columns, and Microsoft.Data.SqlClient 8.0.0 (TdsParser.cs:
        // `col.TdsType = col.IsNullable ? col.MetaType.NullableType : col.MetaType.TDSType`)
        // reads a non-nullable INTN column as fixed-length INT4, misreading its
        // length byte as data (`docs/protocols/spec-ambiguities.md`). Every column
        // here accepts NULL, so all carry fNullable.
        result.put_u16_le(0x0001);
        result.put_u8(col.data_type.tds_type_code());
        if matches!(
            col.data_type,
            crate::query_response::SqlDataType::NVarChar
                | crate::query_response::SqlDataType::NVarCharMax
                | crate::query_response::SqlDataType::VarCharMax
        ) {
            // Required to support string responses (e.g., @@USERAGENT).
            // TDS ColMetadata mandates a 5-byte collation suffix for variable-length types.
            result.put_u16_le(
                if matches!(
                    col.data_type,
                    crate::query_response::SqlDataType::NVarCharMax
                        | crate::query_response::SqlDataType::VarCharMax
                ) {
                    PLP_TYPE_LENGTH_MARKER
                } else {
                    MAX_BOUNDED_STRING_BYTES
                },
            );
            result.put_slice(&col.collation);
        } else if col.data_type == crate::query_response::SqlDataType::VarBinaryMax {
            result.put_u16_le(PLP_TYPE_LENGTH_MARKER);
        } else if col.data_type == crate::query_response::SqlDataType::Json {
            // Native JSON TYPE_INFO consists solely of the type token.
        } else {
            result.put_u8(col.data_type.max_length());
        }

        // MS-TDS 2.2.5.1 and 2.2.7.4: B_VARCHAR length counts 16-bit units.
        put_b_varchar(result, &col.name, "ColMetadata column name");
    }
}

/// Appends ColMetadata, an optional DATACLASSIFICATION token, rows,
/// `trailing_info`, and the `done` token (DONE, or DONEINPROC inside a
/// procedure) closing the set.
fn append_result_set(
    result: &mut BytesMut,
    response: &crate::query_response::QueryResponse,
    data_classification: &[u8],
    trailing_info: &[crate::query_response::InfoMessage],
    more: bool,
    done: TokenType,
) {
    if let Some(terminal_error) = &response.terminal_error {
        for info in &response.info_tokens {
            result.extend_from_slice(&build_info_token(info));
        }
        result.extend_from_slice(&build_error_token(
            terminal_error.number,
            terminal_error.severity,
            &terminal_error.message,
        ));
        for info in trailing_info {
            result.extend_from_slice(&build_info_token(info));
        }
        let status = DONE_ERROR | if more { DONE_MORE } else { 0x0000 };
        result.extend_from_slice(&build_done_family_token(done, status, 0x00C1, 0));
        return;
    }

    append_column_metadata(result, &response.columns);
    // DATACLASSIFICATION follows COLMETADATA when the query reads classified columns.
    result.extend_from_slice(data_classification);

    // Inject Info tokens between ColMetadata and Rows (Fabric DW behavior)
    for info in &response.info_tokens {
        result.extend_from_slice(&build_info_token(info));
    }

    // Serialize each row
    for row in &response.rows {
        result.put_u8(TokenType::Row as u8);
        for value in &row.values {
            value.write_to_buffer(result);
        }
    }

    // Trailing Info tokens: after the last row, before DONE — where SQL Server
    // reports an aggregate warning such as 8153.
    for info in trailing_info {
        result.extend_from_slice(&build_info_token(info));
    }

    let status = if more { DONE_MORE } else { 0x0000 };
    result.extend_from_slice(&build_done_family_token(
        done,
        status,
        0x00C1,
        response.rows.len() as u64,
    ));
}

/// Build an error response
pub fn build_error_response(message: &str) -> BytesMut {
    let response = build_terminal_error_tokens(&crate::query_response::TerminalError::new(
        50000, 16, message,
    ));
    frame_message(PacketType::TabularResult, response)
}

/// MS-TDS 2.2.3.1.2-.5: length and ID are per packet; only the last carries EOM.
pub(crate) fn frame_message(packet_type: PacketType, data: BytesMut) -> BytesMut {
    frame_packets(packet_type, &data, 1, true).0
}

/// Frames `data` into packets of at most [`MAX_PACKET_SIZE`] numbered from
/// `first_id`. Only an `ends_message` part marks its last packet EOM, so a
/// message can go out in parts. Returns the packets and the ID the next part
/// starts from.
pub(crate) fn frame_packets(
    packet_type: PacketType,
    data: &[u8],
    first_id: u8,
    ends_message: bool,
) -> (BytesMut, u8) {
    let max_payload = MAX_PACKET_SIZE - PACKET_HEADER_SIZE;
    let count = data.len().div_ceil(max_payload).max(1);
    let mut out = BytesMut::with_capacity(data.len() + count * PACKET_HEADER_SIZE);
    let mut remaining = data;
    let mut id = first_id;
    for _ in 0..count {
        let (chunk, rest) = remaining.split_at(remaining.len().min(max_payload));
        let mut header =
            PacketHeader::new(packet_type, (PACKET_HEADER_SIZE + chunk.len()) as u16, id);
        if !(ends_message && rest.is_empty()) {
            header.status = PacketStatus::normal();
        }
        header.write(&mut out);
        out.extend_from_slice(chunk);
        remaining = rest;
        id = id.wrapping_add(1);
    }
    (out, id)
}

/// Asserts, in debug builds, that every packet of a response fits the
/// [`MAX_PACKET_SIZE`] the login ENVCHANGE grants, so a response framed as one
/// oversized packet fails every test that draws it.
pub(crate) fn debug_assert_packets_fit(packets: &[u8]) {
    if !cfg!(debug_assertions) {
        return;
    }
    let mut rest = packets;
    while rest.len() >= PACKET_HEADER_SIZE {
        let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        assert!(
            length <= MAX_PACKET_SIZE,
            "the mock framed a {length}-byte TDS packet, above the {MAX_PACKET_SIZE} bytes it granted"
        );
        if length < PACKET_HEADER_SIZE || length > rest.len() {
            return;
        }
        rest = &rest[length..];
    }
}

/// EnvChange subtype for Routing
pub const ENVCHANGE_ROUTING: u8 = 20; // 0x14

/// Build a routing EnvChange token for connection redirection
///
/// This token is sent by the server during login to redirect the client
/// to a different server endpoint (e.g., in Azure SQL Database scenarios).
///
/// # Arguments
/// * `redirect_host` - The hostname of the server to redirect to
/// * `redirect_port` - The port of the server to redirect to
///
/// # Returns
/// A BytesMut containing the complete EnvChange routing token
pub fn build_routing_envchange_token(redirect_host: &str, redirect_port: u16) -> BytesMut {
    let mut token_data = BytesMut::new();

    // EnvChange token (0xE3)
    token_data.put_u8(TokenType::EnvChange as u8);

    // Calculate lengths
    // Server name in UTF-16LE: length prefix (2 bytes) + chars (2 bytes each)
    let server_utf16: Vec<u16> = redirect_host.encode_utf16().collect();
    let server_bytes_len = 2 + (server_utf16.len() * 2); // u16 length + UTF-16LE chars

    // New routing value: protocol (1) + port (2) + server name with length
    let new_value_len = checked_token_u16_len(1 + 2 + server_bytes_len, "Routing ENVCHANGE value");

    // Token body: subtype (1) + new_value_length (2) + new_value + old_value_length (2)
    let token_body_len =
        checked_token_u16_len(1 + 2 + usize::from(new_value_len) + 2, "Routing ENVCHANGE");

    // Token length (little-endian)
    token_data.put_u16_le(token_body_len);

    // Subtype: Routing (0x14 = 20)
    token_data.put_u8(ENVCHANGE_ROUTING);

    // New value length (little-endian)
    token_data.put_u16_le(new_value_len);

    // Protocol: TCP (0x00)
    token_data.put_u8(0x00);

    // Port (little-endian)
    token_data.put_u16_le(redirect_port);

    // Server name: u16 length in chars, then UTF-16LE encoded string
    token_data.put_u16_le(
        u16::try_from(server_utf16.len()).expect("Routing server name exceeds US_VARCHAR limit"),
    );
    for ch in server_utf16 {
        token_data.put_u16_le(ch);
    }

    // Old value length: 0 (no old routing info)
    token_data.put_u16_le(0);

    debug!(
        "Built routing EnvChange token: redirect to {}:{}",
        redirect_host, redirect_port
    );

    token_data
}

/// Build a redirection response for login
///
/// This response is sent instead of a normal login response when the server
/// wants to redirect the client to a different endpoint. The response contains:
/// - LOGINACK token, which [MS-TDS] 2.2.7.9 requires before the route
/// - Routing EnvChange token (tells client where to connect)
/// - DONE token (indicates end of response)
///
/// # Arguments
/// * `redirect_host` - The hostname to redirect to
/// * `redirect_port` - The port to redirect to
///
/// # Returns
/// A BytesMut containing the complete TDS packet with routing response
pub fn build_routing_response(redirect_host: &str, redirect_port: u16) -> BytesMut {
    build_routing_login_response(redirect_host, redirect_port, &[None], true, None, false)
}

/// EnvChange subtype for Enhanced Routing
pub const ENVCHANGE_ENHANCED_ROUTING: u8 = 21; // 0x15

/// Build an Enhanced Routing EnvChange token (MS-TDS 2.2.7.9, type 21) that
/// routes the client to `database` on `redirect_host:redirect_port`.
pub fn build_enhanced_routing_envchange_token(
    redirect_host: &str,
    redirect_port: u16,
    database: &str,
) -> BytesMut {
    let mut routing_data = BytesMut::new();
    routing_data.put_u8(0x00); // Protocol: TCP
    routing_data.put_u16_le(redirect_port);
    for value in [redirect_host, database] {
        put_us_varchar(&mut routing_data, value, "Enhanced routing field");
    }

    let routing_len = checked_token_u16_len(routing_data.len(), "Enhanced routing ENVCHANGE value");
    let token_len = checked_token_u16_len(
        1 + 2 + usize::from(routing_len) + 2,
        "Enhanced routing ENVCHANGE",
    );
    let mut token_data = BytesMut::new();
    token_data.put_u8(TokenType::EnvChange as u8);
    // Subtype (1) + RoutingDataValueLength (2) + RoutingDataValue + empty old value (2)
    token_data.put_u16_le(token_len);
    token_data.put_u8(ENVCHANGE_ENHANCED_ROUTING);
    token_data.put_u16_le(routing_len);
    token_data.extend_from_slice(&routing_data);
    token_data.put_u16_le(0);

    debug!(
        "Built enhanced routing EnvChange token: redirect to {}:{} database {}",
        redirect_host, redirect_port, database
    );

    token_data
}

/// Build a login response that routes the client to `redirect_host:redirect_port`.
///
/// Each entry of `routes` becomes a routing EnvChange: Enhanced Routing
/// (type 21) to that database, or plain routing (type 20) for `None`.
/// [MS-TDS] 2.2.7.9 allows exactly one, after LOGINACK; clearing `login_ack`
/// or passing more routes models a server that breaks those rules. `ack` is
/// the FEATUREEXTACK `IsEnabled` byte for feature `0x0F` (`None` omits it),
/// which servers may send before or after the routing token.
pub fn build_routing_login_response(
    redirect_host: &str,
    redirect_port: u16,
    routes: &[Option<&str>],
    login_ack: bool,
    ack: Option<u8>,
    ack_before_routing: bool,
) -> BytesMut {
    let ack_token = ack.map(build_feature_ext_ack_enhanced_routing);
    let mut response = if login_ack {
        build_login_ack()
    } else {
        BytesMut::new()
    };
    if ack_before_routing && let Some(ref token) = ack_token {
        response.extend_from_slice(token);
    }
    for route in routes {
        response.extend_from_slice(&match route {
            Some(database) => {
                build_enhanced_routing_envchange_token(redirect_host, redirect_port, database)
            }
            None => build_routing_envchange_token(redirect_host, redirect_port),
        });
    }
    if !ack_before_routing && let Some(ref token) = ack_token {
        response.extend_from_slice(token);
    }
    response.extend_from_slice(&build_done_token(0));

    frame_message(PacketType::TabularResult, response)
}

/// Parse a SQL batch from packet data
pub fn parse_sql_batch(data: &[u8]) -> Result<String, ProtocolError> {
    if data.is_empty() {
        return Err(ProtocolError::Protocol("Empty SQL batch".to_string()));
    }

    // Read total length of ALL_HEADERS (DWORD)
    if data.len() < 4 {
        return Err(ProtocolError::Protocol(
            "Invalid SQL batch format".to_string(),
        ));
    }

    let all_headers_len = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if !(4..=data.len()).contains(&all_headers_len) {
        return Err(ProtocolError::Protocol(
            "Invalid ALL_HEADERS length".to_string(),
        ));
    }

    // The rest is the SQL text in UTF-16LE
    let sql_bytes = &data[all_headers_len..];
    let (chunks, remainder) = sql_bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(ProtocolError::Protocol(
            "Invalid UTF-16 in SQL batch".to_string(),
        ));
    }

    // Convert UTF-16LE to String
    let u16_vec: Vec<u16> = chunks
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();

    let sql = String::from_utf16(&u16_vec)
        .map_err(|_| ProtocolError::Protocol("Invalid UTF-16 in SQL batch".to_string()))?;

    debug!("Parsed SQL: {}", sql.trim());
    Ok(sql.trim().to_string())
}

/// Header types within ALL_HEADERS: Query Notifications (MS-TDS 2.2.5.3.1),
/// Transaction Descriptor (2.2.5.3.2) and Trace Activity (2.2.5.3.3).
const HEADER_TYPE_QUERY_NOTIFICATIONS: u16 = 0x0001;
const HEADER_TYPE_TRANSACTION_DESCRIPTOR: u16 = 0x0002;
const HEADER_TYPE_TRACE_ACTIVITY: u16 = 0x0003;

/// Parses the ALL_HEADERS block that leads a `SqlBatch`/`RpcRequest` packet
/// body and returns the TransactionDescriptor header's
/// `(TransactionDescriptor, OutstandingRequestCount)`, if one is present.
///
/// `ConnectionProcessor` records the result of every call in
/// [`ConnectionInfo::transaction_descriptor_headers`], so a test can assert a
/// client honored MS-TDS 2.2.5.3.2 — "The TransactionDescriptor MUST be 0,
/// and OutstandingRequestCount MUST be 1 if the connection is operating in
/// autocommit mode" — without the mock server itself enforcing it.
///
/// [`ConnectionInfo::transaction_descriptor_headers`]: crate::server::ConnectionInfo::transaction_descriptor_headers
pub fn parse_transaction_descriptor_header(data: &[u8]) -> Option<(u64, u32)> {
    if data.len() < 4 {
        return None;
    }
    let all_headers_len = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if !(4..=data.len()).contains(&all_headers_len) {
        return None;
    }

    // Walk the individual headers within [4, all_headers_len): each starts
    // with its own 4-byte length (inclusive of itself) followed by a 2-byte
    // HeaderType.
    let mut offset = 4;
    while offset + 6 <= all_headers_len {
        let header_len = u32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        let header_type = u16::from_le_bytes([data[offset + 4], data[offset + 5]]);

        if header_len < 6 || header_len > all_headers_len - offset {
            return None;
        }

        // MS-TDS 2.2.5.3.2: Transaction Descriptor HeaderLength is always 18 bytes.
        if header_type == HEADER_TYPE_TRANSACTION_DESCRIPTOR
            && header_len == TRANSACTION_DESCRIPTOR_HEADER_LENGTH
        {
            let td_start = offset + 6;
            let transaction_descriptor =
                u64::from_le_bytes(data[td_start..td_start + 8].try_into().ok()?);
            let count_start = td_start + 8;
            let outstanding_request_count =
                u32::from_le_bytes(data[count_start..count_start + 4].try_into().ok()?);
            return Some((transaction_descriptor, outstanding_request_count));
        }

        offset += header_len;
    }

    None
}

/// A Transaction Descriptor header's HeaderLength: its own 6 bytes, then an
/// 8-byte TransactionDescriptor and a 4-byte OutstandingRequestCount
/// (MS-TDS 2.2.5.3.2).
const TRANSACTION_DESCRIPTOR_HEADER_LENGTH: usize = 18;

/// A Trace Activity header's HeaderLength: its own 6 bytes, then a 16-byte
/// activity GUID and a 4-byte ActivitySequence (MS-TDS 2.2.5.3.3).
const TRACE_ACTIVITY_HEADER_LENGTH: usize = 26;

/// The error answering a request `MS-TDS 2.2.5.3.3` requires the server to
/// reject "with a TDS protocol error". Neither `2.2.5.3.3` nor `3.3.5.9` names
/// a specific error number or message and SQL Server's is unverified, so this
/// is the mock's own stand-in (`docs/protocols/spec-ambiguities.md`).
pub(crate) const TRACE_ACTIVITY_REJECTION: &str =
    "TDS protocol error: a Trace Activity header below TDS 7.4 (MS-TDS 2.2.5.3.3)";

/// The RequestTypes MS-TDS 2.2.6.9 defines for a transaction manager request.
const TM_REQUEST_TYPES: [u16; 7] = [0, 1, 5, 6, 7, 8, 9];

/// What [`check_request_body`] found in the body of a request.
pub(crate) struct RequestBodyCheck {
    /// Every rule the body breaks, each naming its section.
    pub(crate) breaches: Vec<String>,
    /// The error to answer with instead of running the request, when a rule
    /// it breaks names the server's reaction.
    pub(crate) rejection: Option<&'static str>,
    /// True when a `TransactionManager` request carries a defined `RequestType`
    /// with a malformed `MS-TDS 2.2.6.9` `RequestPayload`.
    pub(crate) tm_payload_invalid: bool,
}

/// How the body of a batch, RPC or transaction manager request breaks the
/// rules MS-TDS puts on it, each naming its section: ALL_HEADERS (2.2.5.3 to
/// 2.2.5.3.3), a batch's SQLText (2.2.6.7) and a transaction manager
/// request's RequestType (2.2.6.9). `login_ack_tds_version` is the version the
/// server granted, below 7.4 of which a Trace Activity header is forbidden
/// and its request rejected.
///
/// Header values are not checked: under MARS, `Microsoft.Data.SqlClient` 8.0.0
/// (`TdsParser.cs` `WriteMarsHeaderData`, writing `IncrementAndObtainOpenResultCount`)
/// sends an `OutstandingRequestCount` above 1 for concurrent autocommit readers
/// (`MS-TDS 2.2.5.3.2` in `docs/protocols/spec-ambiguities.md`). SQLText is not decoded, as a lone
/// surrogate is text rather than wire structure, and it follows ALL_HEADERS
/// directly because the mock negotiates no enclave (2.2.6.7). The body starts
/// with ALL_HEADERS, as every request parser in the mock assumes; TDS 7.0 and
/// 7.1, which have none (2.2.5.3), are not modeled.
pub(crate) fn check_request_body(
    packet_type: PacketType,
    body: &[u8],
    login_ack_tds_version: u32,
) -> RequestBodyCheck {
    let mut breaches = Vec::new();
    let mut rejection = None;
    let mut tm_payload_invalid = false;
    let Some(&total) = body.first_chunk::<4>() else {
        breaches.push(format!(
            "has {} bytes, too few for ALL_HEADERS' TotalLength (MS-TDS 2.2.5.3)",
            body.len()
        ));
        return RequestBodyCheck {
            breaches,
            rejection,
            tm_payload_invalid,
        };
    };
    let total = u32::from_le_bytes(total) as usize;
    if !(4..=body.len()).contains(&total) {
        breaches.push(format!(
            "gives ALL_HEADERS a TotalLength of {total} in a body of {} bytes (MS-TDS 2.2.5.3)",
            body.len()
        ));
        return RequestBodyCheck {
            breaches,
            rejection,
            tm_payload_invalid,
        };
    }

    // Query Notifications, Transaction Descriptor and Trace Activity headers.
    let mut counts = [0usize; 3];
    let mut offset = 4;
    let mut whole = true;
    while offset < total {
        let Some(head) = body[offset..total].first_chunk::<6>() else {
            breaches.push(format!(
                "leaves {} bytes of ALL_HEADERS after its last header, too few for another \
                 (MS-TDS 2.2.5.3)",
                total - offset
            ));
            whole = false;
            break;
        };
        let header_len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let fits = header_len <= total - offset;
        if header_len < 6 || !fits {
            breaches.push(format!(
                "has an ALL_HEADERS header at offset {offset} whose HeaderLength {header_len} \
                 does not fit TotalLength {total} (MS-TDS 2.2.5.3)"
            ));
            whole = false;
            // Below 6 bytes, HeaderType lies outside the header's own length.
            if header_len < 6 {
                break;
            }
        }
        // A header that overruns TotalLength still names its type, so the rules
        // on that type's presence hold; only its data cannot be checked.
        match u16::from_le_bytes([head[4], head[5]]) {
            HEADER_TYPE_QUERY_NOTIFICATIONS => {
                counts[0] += 1;
                if fits {
                    breaches.extend(query_notifications_breaches(
                        &body[offset + 6..offset + header_len],
                    ));
                }
            }
            HEADER_TYPE_TRANSACTION_DESCRIPTOR => {
                counts[1] += 1;
                if fits && header_len != TRANSACTION_DESCRIPTOR_HEADER_LENGTH {
                    breaches.push(format!(
                        "has a Transaction Descriptor header of {header_len} bytes, not \
                         {TRANSACTION_DESCRIPTOR_HEADER_LENGTH} (MS-TDS 2.2.5.3.2)"
                    ));
                }
            }
            HEADER_TYPE_TRACE_ACTIVITY => {
                counts[2] += 1;
                if fits && header_len != TRACE_ACTIVITY_HEADER_LENGTH {
                    breaches.push(format!(
                        "has a Trace Activity header of {header_len} bytes, not \
                         {TRACE_ACTIVITY_HEADER_LENGTH} (MS-TDS 2.2.5.3.3)"
                    ));
                }
            }
            undefined => breaches.push(format!(
                "has an ALL_HEADERS header of undefined type 0x{undefined:04X} (MS-TDS 2.2.5.3)"
            )),
        }
        if !fits {
            break;
        }
        offset += header_len;
    }
    // Only an absent header needs the whole walk; a rule on a header that was
    // seen holds whatever follows it.
    if whole && counts[1] == 0 {
        breaches.push(
            "has no Transaction Descriptor header, which it requires (MS-TDS 2.2.5.3)".to_string(),
        );
    }
    let names = [
        "Query Notifications",
        "Transaction Descriptor",
        "Trace Activity",
    ];
    for (name, count) in names.into_iter().zip(counts) {
        if count > 1 {
            breaches.push(format!(
                "has {count} {name} headers, where each appears at most once (MS-TDS 2.2.5.3)"
            ));
        }
    }
    if counts[0] > 0 && matches!(packet_type, PacketType::TransactionManager) {
        breaches.push(
            "carries a Query Notifications header, which a transaction manager request must \
             not (MS-TDS 2.2.5.3)"
                .to_string(),
        );
    }
    // LOGINACK names TDS 7.0 to 7.3 with a leading byte of 0x07 or 0x71 to 0x73
    // (MS-TDS 2.2.7.14). There the server MUST reject the request with a TDS
    // protocol error (2.2.5.3.3).
    if counts[2] > 0 && matches!(login_ack_tds_version >> 24, 0x07 | 0x71..=0x73) {
        breaches.push(
            "carries a Trace Activity header, which a client must not send below TDS 7.4 \
             (MS-TDS 2.2.5.3.3)"
                .to_string(),
        );
        rejection = Some(TRACE_ACTIVITY_REJECTION);
    }

    let rest = &body[total..];
    match packet_type {
        PacketType::SqlBatch if rest.len() % 2 == 1 => breaches.push(format!(
            "has a SQLText of {} bytes, not whole UTF-16 code units (MS-TDS 2.2.6.7)",
            rest.len()
        )),
        PacketType::TransactionManager => match rest.split_first_chunk::<2>() {
            None => {
                breaches.push("has no RequestType after ALL_HEADERS (MS-TDS 2.2.6.9)".to_string())
            }
            Some((&request_type, payload)) => {
                let request_type = u16::from_le_bytes(request_type);
                if !TM_REQUEST_TYPES.contains(&request_type) {
                    breaches.push(format!(
                        "names RequestType {request_type}, which is undefined; a server SHOULD \
                         disconnect (MS-TDS 2.2.6.9)"
                    ));
                } else if let Some(breach) = tm_payload_breach(request_type, payload) {
                    breaches.push(breach);
                    tm_payload_invalid = true;
                }
            }
        },
        _ => {}
    }
    RequestBodyCheck {
        breaches,
        rejection,
        tm_payload_invalid,
    }
}

fn check_tm_name<'a>(payload: &'a [u8], non_empty: bool, label: &str) -> Result<&'a [u8], String> {
    let Some((&len, rest)) = payload.split_first() else {
        return Err(format!("truncated before {label} length (MS-TDS 2.2.6.9)"));
    };
    let len = usize::from(len);
    if (non_empty && len == 0) || !len.is_multiple_of(2) || rest.len() < len {
        return Err(format!("invalid {label} length {len} (MS-TDS 2.2.6.9)"));
    }
    Ok(&rest[len..])
}

fn check_tm_begin(payload: &[u8]) -> Result<(), String> {
    let Some((&iso, rest)) = payload.split_first() else {
        return Err("truncated before ISOLATION_LEVEL (MS-TDS 2.2.6.9)".into());
    };
    if iso > 0x05 {
        return Err(format!(
            "invalid ISOLATION_LEVEL 0x{iso:02X} (MS-TDS 2.2.6.9)"
        ));
    }
    let tail = check_tm_name(rest, false, "BEGIN_XACT_NAME")?;
    tail.is_empty()
        .then_some(())
        .ok_or_else(|| "trailing bytes after BEGIN_XACT_NAME (MS-TDS 2.2.6.9)".into())
}

fn tm_payload_breach(request_type: u16, payload: &[u8]) -> Option<String> {
    let res = match request_type {
        0 if payload != [0, 0] => Err("invalid TM_GET_DTC_ADDRESS payload (MS-TDS 2.2.6.9)".into()),
        1 => match payload.split_first_chunk::<2>() {
            Some((&n, r)) if usize::from(u16::from_le_bytes(n)) == r.len() => Ok(()),
            _ => Err("invalid TM_PROPAGATE_XACT buffer length (MS-TDS 2.2.6.9)".into()),
        },
        TM_BEGIN_XACT => check_tm_begin(payload),
        6 if !payload.is_empty() => {
            Err("unexpected TM_PROMOTE_XACT payload (MS-TDS 2.2.6.9)".into())
        }
        TM_COMMIT_XACT | TM_ROLLBACK_XACT => {
            check_tm_name(payload, false, "XACT_NAME").and_then(|r| {
                let Some((&flags, tail)) = r.split_first() else {
                    return Err("truncated before XACT_FLAGS (MS-TDS 2.2.6.9)".into());
                };
                // MS-TDS 2.2.6.9 / 2.2.5.1: ignore the seven FRESERVEDBITs.
                if tail.is_empty() {
                    Ok(())
                } else if flags & TM_BEGIN_NEW_XACT != 0 {
                    check_tm_begin(tail)
                } else {
                    Err("trailing bytes after XACT_FLAGS (MS-TDS 2.2.6.9)".into())
                }
            })
        }
        9 => check_tm_name(payload, true, "SAVE_XACT_NAME").and_then(|t| {
            t.is_empty()
                .then_some(())
                .ok_or_else(|| "trailing bytes after SAVE_XACT_NAME (MS-TDS 2.2.6.9)".into())
        }),
        _ => Ok(()),
    };
    res.err()
}

/// How a Query Notifications header's HeaderData breaks MS-TDS 2.2.5.3.1:
/// NotifyId and SSBDeployment are each a USHORT byte count and that many bytes
/// of UTF-16, and only a 4-byte NotifyTimeout may follow. A field of an odd
/// count still ends where its count says, so the fields after it are checked.
#[allow(dead_code)]
fn query_notifications_breaches(data: &[u8]) -> Vec<String> {
    let mut breaches = Vec::new();
    let mut rest = data;
    for field in ["NotifyId", "SSBDeployment"] {
        let Some((&count, tail)) = rest.split_first_chunk::<2>() else {
            breaches.push(format!(
                "has a Query Notifications header that ends before {field}'s length \
                 (MS-TDS 2.2.5.3.1)"
            ));
            return breaches;
        };
        let count = usize::from(u16::from_le_bytes(count));
        if count > tail.len() {
            breaches.push(format!(
                "has a Query Notifications header whose {field} byte count, {count}, runs past \
                 its HeaderLength (MS-TDS 2.2.5.3.1)"
            ));
            return breaches;
        }
        if count % 2 == 1 {
            breaches.push(format!(
                "has a Query Notifications header whose {field} byte count, {count}, is odd \
                 (MS-TDS 2.2.5.3.1)"
            ));
        }
        rest = &tail[count..];
    }
    if !matches!(rest.len(), 0 | 4) {
        breaches.push(format!(
            "has a Query Notifications header with {} bytes after SSBDeployment, where only a \
             4-byte NotifyTimeout may follow (MS-TDS 2.2.5.3.1)",
            rest.len()
        ));
    }
    breaches
}

/// Test oracles for the mock's responses, written from MS-TDS rather than
/// from the code that frames them.
#[cfg(test)]
pub(crate) mod test_oracle {
    use super::{MAX_PACKET_SIZE, PACKET_HEADER_SIZE};

    /// MS-TDS 2.2.6.6 RPC framing for `sp_prepare 'SELECT 1'` with `RETURN_METADATA`.
    pub(crate) const PREPARE_WITH_METADATA: &[u8] = &[
        22, 0, 0, 0, 18, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, // ALL_HEADERS
        0xff, 0xff, 11, 0, 0, 0, // ProcID and OptionFlags
        0, 1, 0x26, 4, 0, // output handle
        0, 0, 0xe7, 2, 0, 9, 4, 0xd0, 0, 0x34, 0xff, 0xff, // NULL @params
        0, 0, 0xe7, 16, 0, 9, 4, 0xd0, 0, 0x34, 16, 0, // @stmt
        b'S', 0, b'E', 0, b'L', 0, b'E', 0, b'C', 0, b'T', 0, b' ', 0, b'1', 0, // SELECT 1
        0, 0, 0x26, 4, 4, 1, 0, 0, 0, // @options
    ];

    pub(crate) fn prepare_requests() -> [Vec<u8>; 3] {
        let mut invalid = PREPARE_WITH_METADATA.to_vec();
        let n = invalid.len();
        invalid[n - 4] = 0;
        [
            invalid,
            PREPARE_WITH_METADATA[..n - 9].to_vec(),
            PREPARE_WITH_METADATA.to_vec(),
        ]
    }

    /// SQL Server 2025 LocalDB: see MS-TDS 2.2.6.6 in docs/protocols/spec-ambiguities.md.
    pub(crate) fn assert_prepare_columns(tokens: &[u8], column: &str, name: &str, handle: i32) {
        // One nullable INT column in the mock's representation (MS-TDS 2.2.7.4).
        let mut expected = vec![0x81, 1, 0, 0, 0, 0, 0, 1, 0, 0x26, 4];
        expected.push(column.encode_utf16().count().try_into().unwrap());
        expected.extend(column.encode_utf16().flat_map(u16::to_le_bytes));
        expected.extend_from_slice(&[0xff, 0x11, 0, 0xc1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[0x79, 0, 0, 0, 0]);
        expected.extend_from_slice(&[0xac, 0, 0, name.encode_utf16().count().try_into().unwrap()]);
        expected.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        expected.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0x26, 4, 4]);
        expected.extend_from_slice(&handle.to_le_bytes());
        expected.extend_from_slice(&[0xfe, 0, 0, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(tokens, expected);
    }

    pub(crate) fn assert_prepare_option_error(tokens: &[u8], name: &str) {
        assert_eq!(tokens[0], 0xaa);
        assert_eq!(&tokens[3..9], &[214, 0, 0, 0, 3, 16]);
        let size = usize::from(u16::from_le_bytes([tokens[9], tokens[10]])) * 2;
        let message = "Procedure expects parameter '@options' of type 'int'.";
        assert_eq!(
            &tokens[11..11 + size],
            message
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        );
        let end = 3 + usize::from(u16::from_le_bytes([tokens[1], tokens[2]]));
        assert_eq!(&tokens[11 + size..end], &[0, 0, 1, 0, 0, 0]);
        let mut tail = vec![
            0x79,
            214,
            0,
            0,
            0,
            0xac,
            0,
            0,
            name.encode_utf16().count().try_into().unwrap(),
        ];
        tail.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        tail.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0x26, 4, 0]); // explicit NULL
        tail.extend_from_slice(&[0xfe, 2, 0, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&tokens[end..], tail);
    }

    /// The payload of `wire`, one message framed as MS-TDS 2.2.3.1 requires:
    /// every packet within the [`MAX_PACKET_SIZE`] the mock grants, packet IDs
    /// counting up by one from 1, and EOM on the last packet only.
    pub(crate) fn message_payload(wire: &[u8]) -> Vec<u8> {
        let mut payload = Vec::new();
        let mut rest = wire;
        let mut id = 1u8;
        loop {
            assert!(rest.len() >= PACKET_HEADER_SIZE, "no EOM in {wire:02X?}");
            let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
            assert!(
                (PACKET_HEADER_SIZE..=MAX_PACKET_SIZE).contains(&length) && length <= rest.len(),
                "packet {id} has Length {length}"
            );
            assert_eq!(rest[6], id, "packet ID");
            payload.extend_from_slice(&rest[PACKET_HEADER_SIZE..length]);
            let ends_message = rest[1] & 0x01 != 0;
            rest = &rest[length..];
            if ends_message {
                assert!(
                    rest.is_empty(),
                    "{} bytes follow the EOM packet",
                    rest.len()
                );
                return payload;
            }
            id = id.wrapping_add(1);
        }
    }

    /// `tokens` as `"INFO 50010"`, `"ERROR 3981"`, `"ENVCHANGE 8"` (by type) and
    /// `"DONE"`: ERROR, INFO and ENVCHANGE span a USHORT length, and a DONE
    /// twelve bytes after its type (MS-TDS 2.2.7).
    pub(crate) fn token_names(mut tokens: &[u8]) -> Vec<String> {
        let mut names = Vec::new();
        while let Some(&token) = tokens.first() {
            let length =
                |tokens: &[u8]| 3 + usize::from(u16::from_le_bytes([tokens[1], tokens[2]]));
            let number = |tokens: &[u8]| u32::from_le_bytes(tokens[3..7].try_into().unwrap());
            let (name, size) = match token {
                0xAA => (format!("ERROR {}", number(tokens)), length(tokens)),
                0xAB => (format!("INFO {}", number(tokens)), length(tokens)),
                0xE3 => (format!("ENVCHANGE {}", tokens[3]), length(tokens)),
                0xFD => ("DONE".to_string(), 13),
                other => panic!("unexpected token 0x{other:02X}"),
            };
            names.push(name);
            tokens = &tokens[size..];
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_packet_header_parse() {
        let mut buf = BytesMut::new();
        buf.put_u8(0x01); // SqlBatch
        buf.put_u8(0x01); // EOM
        buf.put_u16(100); // Length
        buf.put_u16(0); // SPID
        buf.put_u8(1); // Packet ID
        buf.put_u8(0); // Window

        let header = PacketHeader::parse(&mut buf)
            .expect("packet header parsing should succeed for a valid test packet");
        assert_eq!(header.packet_type, PacketType::SqlBatch);
        assert!(header.status.is_end_of_message());
        assert_eq!(header.length, 100);
    }

    /// A packet's Length counts its 8-byte header and stays within the 4,096
    /// bytes the mock negotiates, which are also the limit before login
    /// (MS-TDS 2.2.3.1.3); its login ENVCHANGE grants no other size (2.2.7.9).
    #[test]
    fn packet_header_length_stays_within_the_negotiated_packet_size() {
        for (length, valid) in [
            (7, false),
            (8, true),
            (4096, true),
            (4097, false),
            (u16::MAX, false),
        ] {
            let [high, low] = u16::to_be_bytes(length);
            let header = [0x01, 0x01, high, low, 0, 0, 1, 0];
            match PacketHeader::parse(&mut &header[..]) {
                Ok(header) => assert!(valid && header.length == length, "length {length}"),
                Err(ProtocolError::Protocol(message)) => {
                    assert!(!valid && message.contains(&length.to_string()), "{message}")
                }
                Err(other) => panic!("length {length}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_prelogin_response() {
        // MS-TDS 2.2.6.5: option offsets and lengths are big-endian.
        assert_eq!(
            build_prelogin_response().as_ref(),
            [
                0x04, 0x01, 0x00, 0x20, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x10, 0x00, 0x06, 0x01,
                0x00, 0x16, 0x00, 0x01, 0x04, 0x00, 0x17, 0x00, 0x01, 0xff, 0x10, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x02, 0x00,
            ]
        );
        assert_eq!(
            build_prelogin_response_full(true, true, true, 16).as_ref(),
            [
                0x04, 0x01, 0x00, 0x26, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x15, 0x00, 0x06, 0x01,
                0x00, 0x1b, 0x00, 0x01, 0x04, 0x00, 0x1c, 0x00, 0x01, 0x06, 0x00, 0x1d, 0x00, 0x01,
                0xff, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x01,
            ]
        );
        // ENCRYPTION is ENCRYPT_NOT_SUP (0x02) or ENCRYPT_ON (0x01); MARS stays off.
        for (supported, encryption) in [(false, 0x02), (true, 0x01)] {
            assert_eq!(
                build_prelogin_response_with_encryption(supported).as_ref(),
                [
                    0x04, 0x01, 0x00, 0x20, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x10, 0x00, 0x06,
                    0x01, 0x00, 0x16, 0x00, 0x01, 0x04, 0x00, 0x17, 0x00, 0x01, 0xff, 0x10, 0x00,
                    0x00, 0x00, 0x00, 0x00, encryption, 0x00,
                ],
                "encryption supported: {supported}"
            );
        }
    }

    /// Validates client PRELOGIN option directories (MS-TDS 2.2.6.5): VERSION
    /// (6 bytes) must come first, TERMINATOR (0xFF) must end the directory, all
    /// option data ranges must stay after the directory and within the body, and
    /// MARS (when present) must be 1 byte of 0x00 or 0x01.
    #[test]
    fn prelogin_mars_option_is_read_up_to_the_edges_of_the_body() {
        // VERSION at 11 and MARS at 17, after two entries and the terminator.
        let directory = [
            0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x11, 0x00, 0x01, 0xFF,
        ];
        let version = [16, 0, 0, 0, 0, 0];
        let version_only = [0x00, 0x00, 0x06, 0x00, 0x06, 0xFF];
        // VERSION + 4-byte THREADID + terminator.
        let with_thread_id = [
            0x00, 0x00, 0x0B, 0x00, 0x06, 0x03, 0x00, 0x11, 0x00, 0x04, 0xFF,
        ];
        // VERSION + empty NUL-terminated INSTOPT ([0x00]) + ENCRYPT_CLIENT_CERT_REQ (0x83) + FEDAUTH (0x01).
        let with_valid_options = [
            &[
                0x00, 0x00, 0x15, 0x00, 0x06, 0x01, 0x00, 0x1B, 0x00, 0x01, 0x02, 0x00, 0x1C, 0x00,
                0x01, 0x06, 0x00, 0x1D, 0x00, 0x01, 0xFF,
            ][..],
            &version,
            &[0x83, 0x00, 0x01],
        ]
        .concat();
        // Valid adjacent out-of-order payloads: MARS at 11..12, VERSION at 12..18.
        let reversed_adjacent = [
            0x00, 0x00, 0x0C, 0x00, 0x06, 0x04, 0x00, 0x0B, 0x00, 0x01, 0xFF,
        ];
        for (case, body, expected) in [
            (
                "VERSION only (no MARS)",
                [&version_only[..], &version].concat(),
                false,
            ),
            (
                "VERSION + 4-byte client THREADID",
                [&with_thread_id[..], &version, &[0, 0, 0, 1]].concat(),
                false,
            ),
            (
                "VERSION + valid ENCRYPTION/INSTOPT/FEDAUTH",
                with_valid_options,
                false,
            ),
            ("MARS on", [&directory[..], &version, &[1]].concat(), true),
            ("MARS off", [&directory[..], &version, &[0]].concat(), false),
            (
                "adjacent reversed payloads (MARS before VERSION)",
                [&reversed_adjacent[..], &[1], &version].concat(),
                true,
            ),
        ] {
            assert_eq!(
                parse_prelogin_mars_requested(&body).expect(case),
                expected,
                "{case}"
            );
        }

        for (case, body) in [
            ("empty body", vec![]),
            ("terminator only (missing VERSION)", vec![0xFF]),
            (
                "MARS without VERSION",
                vec![0x04, 0x00, 0x06, 0x00, 0x01, 0xFF, 0x01],
            ),
            (
                "MARS aliasing VERSION minor-version byte",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x0C, 0x00, 0x01, 0xFF, 0x10, 0x01,
                    0x00, 0x00, 0x00, 0x00,
                ],
            ),
            (
                "partial tail overlap between VERSION and ENCRYPTION",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x01, 0x00, 0x10, 0x00, 0x02, 0xFF, 0x10, 0x00,
                    0x00, 0x00, 0x00, 0x00, 0x02,
                ],
            ),
            (
                "identical non-empty ranges for VERSION and INSTOPT",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x02, 0x00, 0x0B, 0x00, 0x06, 0xFF, 0x10, 0x00,
                    0x00, 0x00, 0x00, 0x00,
                ],
            ),
            (
                "oversized ENCRYPTION (length 2) alongside MARS on",
                vec![
                    0x00, 0x00, 0x10, 0x00, 0x06, 0x01, 0x00, 0x16, 0x00, 0x02, 0x04, 0x00, 0x18,
                    0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0, 0x02, 0x00, 0x01,
                ],
            ),
            (
                "zero-length ENCRYPTION",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x01, 0x00, 0x11, 0x00, 0x00, 0xFF, 16, 0, 0, 0,
                    0, 0,
                ],
            ),
            (
                "invalid ENCRYPTION byte value 0x05",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x01, 0x00, 0x11, 0x00, 0x01, 0xFF, 16, 0, 0, 0,
                    0, 0, 0x05,
                ],
            ),
            (
                "ENCRYPT_CLIENT_CERT with ENCRYPT_NOT_SUP (0x82)",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x01, 0x00, 0x11, 0x00, 0x01, 0xFF, 16, 0, 0, 0,
                    0, 0, 0x82,
                ],
            ),
            (
                "duplicate ENCRYPTION token",
                vec![
                    0x00, 0x00, 0x10, 0x00, 0x06, 0x01, 0x00, 0x16, 0x00, 0x01, 0x01, 0x00, 0x17,
                    0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0, 0x02, 0x02,
                ],
            ),
            (
                "INSTOPT length 0 (MS-TDS 2.2.6.5 requires *BYTE %x00)",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x02, 0x00, 0x11, 0x00, 0x00, 0xFF, 16, 0, 0, 0,
                    0, 0,
                ],
            ),
            (
                "INSTOPT missing NUL terminator",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x02, 0x00, 0x11, 0x00, 0x05, 0xFF, 16, 0, 0, 0,
                    0, 0, b'M', b'S', b'S', b'Q', b'L',
                ],
            ),
            (
                "INSTOPT with embedded NUL before terminator",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x02, 0x00, 0x11, 0x00, 0x04, 0xFF, 16, 0, 0, 0,
                    0, 0, b'A', 0x00, b'B', 0x00,
                ],
            ),
            (
                "THREADID length 0 (server-only; client UL_THREADID must be 4 bytes)",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x03, 0x00, 0x11, 0x00, 0x00, 0xFF, 16, 0, 0, 0,
                    0, 0,
                ],
            ),
            (
                "THREADID length 3 (must be 4)",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x03, 0x00, 0x11, 0x00, 0x03, 0xFF, 16, 0, 0, 0,
                    0, 0, 1, 2, 3,
                ],
            ),
            (
                "zero-length THREADID with offset pointing into directory",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x03, 0x00, 0x00, 0x00, 0x00, 0xFF, 16, 0, 0, 0,
                    0, 0,
                ],
            ),
            (
                "TRACEID length 0 (must be 36)",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x05, 0x00, 0x11, 0x00, 0x00, 0xFF, 16, 0, 0, 0,
                    0, 0,
                ],
            ),
            (
                "TRACEID length 16 (must be 36)",
                [
                    &[
                        0x00, 0x00, 0x0B, 0x00, 0x06, 0x05, 0x00, 0x11, 0x00, 0x10, 0xFF, 16, 0, 0,
                        0, 0, 0,
                    ][..],
                    &[0u8; 16],
                ]
                .concat(),
            ),
            (
                "FEDAUTHREQUIRED length 2 (must be 1)",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x06, 0x00, 0x11, 0x00, 0x02, 0xFF, 16, 0, 0, 0,
                    0, 0, 0x01, 0x00,
                ],
            ),
            (
                "FEDAUTHREQUIRED client value 0x00 (MS-TDS 2.2.6.5 requires 0x01)",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x06, 0x00, 0x11, 0x00, 0x01, 0xFF, 16, 0, 0, 0,
                    0, 0, 0x00,
                ],
            ),
            (
                "FEDAUTHREQUIRED invalid value 2",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x06, 0x00, 0x11, 0x00, 0x01, 0xFF, 16, 0, 0, 0,
                    0, 0, 0x02,
                ],
            ),
            (
                "NONCEOPT length 31 (must be 32)",
                [
                    &[
                        0x00, 0x00, 0x0B, 0x00, 0x06, 0x07, 0x00, 0x11, 0x00, 0x1F, 0xFF, 16, 0, 0,
                        0, 0, 0,
                    ][..],
                    &[0u8; 31],
                ]
                .concat(),
            ),
            (
                "unknown PRELOGIN option token 0x08",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x08, 0x00, 0x11, 0x00, 0x01, 0xFF, 16, 0, 0, 0,
                    0, 0, 0x00,
                ],
            ),
            (
                "unreferenced trailing bytes after VERSION payload",
                vec![
                    0x00, 0x00, 0x06, 0x00, 0x06, 0xFF, 16, 0, 0, 0, 0, 0, 0xDE, 0xAD,
                ],
            ),
            (
                "unreferenced gap between VERSION and MARS payloads",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x13, 0x00, 0x01, 0xFF, 16, 0, 0, 0,
                    0, 0, 0xAA, 0xBB, 0x01,
                ],
            ),
            (
                "VERSION not first",
                vec![
                    0x04, 0x00, 0x0B, 0x00, 0x01, 0x00, 0x00, 0x0C, 0x00, 0x06, 0xFF, 0x01, 16, 0,
                    0, 0, 0, 0,
                ],
            ),
            (
                "duplicate VERSION",
                vec![
                    0x00, 0x00, 0x0B, 0x00, 0x06, 0x00, 0x00, 0x0B, 0x00, 0x06, 0xFF, 16, 0, 0, 0,
                    0, 0,
                ],
            ),
            (
                "VERSION length 5",
                vec![0x00, 0x00, 0x06, 0x00, 0x05, 0xFF, 16, 0, 0, 0, 0],
            ),
            (
                "VERSION length 7",
                vec![0x00, 0x00, 0x06, 0x00, 0x07, 0xFF, 16, 0, 0, 0, 0, 0, 0],
            ),
            (
                "MARS length 2 running past body",
                [
                    &[
                        0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x11, 0x00, 0x02, 0xFF,
                    ][..],
                    &version,
                    &[0x01],
                ]
                .concat(),
            ),
            (
                "MARS length 2 inside body",
                [
                    &[
                        0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x11, 0x00, 0x02, 0xFF,
                    ][..],
                    &version,
                    &[0x01, 0x00],
                ]
                .concat(),
            ),
            (
                "MARS length 0",
                [
                    &[
                        0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x11, 0x00, 0x00, 0xFF,
                    ][..],
                    &version,
                ]
                .concat(),
            ),
            (
                "MARS invalid value 2",
                [&directory[..], &version, &[2]].concat(),
            ),
            (
                "duplicate MARS",
                [
                    &[
                        0x00, 0x00, 0x10, 0x00, 0x06, 0x04, 0x00, 0x16, 0x00, 0x01, 0x04, 0x00,
                        0x16, 0x00, 0x01, 0xFF,
                    ][..],
                    &version,
                    &[1],
                ]
                .concat(),
            ),
            (
                "data overlapping directory",
                [
                    &[
                        0x00, 0x00, 0x0B, 0x00, 0x06, 0x04, 0x00, 0x04, 0x00, 0x01, 0xFF,
                    ][..],
                    &version,
                ]
                .concat(),
            ),
            (
                "data offset at the end",
                [&directory[..], &version].concat(),
            ),
            ("no terminator", vec![0x00, 0x00, 0x05, 0x00, 0x06]),
            ("an entry cut short", vec![0x00, 0x00]),
        ] {
            assert!(
                matches!(
                    parse_prelogin_mars_requested(&body),
                    Err(ProtocolError::Protocol(_))
                ),
                "{case} must return ProtocolError"
            );
        }
        for (case, body) in [
            (
                "strict mode ignores ENCRYPTION 0x20",
                vec![
                    0x00, 0x00, 0x10, 0x00, 0x06, 0x01, 0x00, 0x16, 0x00, 0x01, 0x04, 0x00, 0x17,
                    0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0, 0x20, 0x01,
                ],
            ),
            (
                "strict mode ignores ENCRYPTION 0x82",
                vec![
                    0x00, 0x00, 0x10, 0x00, 0x06, 0x01, 0x00, 0x16, 0x00, 0x01, 0x04, 0x00, 0x17,
                    0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0, 0x82, 0x01,
                ],
            ),
        ] {
            assert!(
                matches!(
                    parse_prelogin_mars_requested(&body),
                    Err(ProtocolError::Protocol(_))
                ),
                "pre-TLS mode must reject {case}"
            );
            assert!(
                parse_prelogin_mars_requested_for_mode(&body, true).expect(case),
                "{case} must negotiate MARS"
            );
        }
        // Strict mode still enforces ENCRYPTION option length == 1.
        assert!(matches!(
            parse_prelogin_mars_requested_for_mode(
                &[
                    0x00, 0x00, 0x10, 0x00, 0x06, 0x01, 0x00, 0x16, 0x00, 0x02, 0x04, 0x00, 0x18,
                    0x00, 0x01, 0xFF, 16, 0, 0, 0, 0, 0, 0x20, 0x00, 0x01,
                ],
                true
            ),
            Err(ProtocolError::Protocol(_))
        ));
    }

    #[test]
    fn test_select_one_result() {
        use crate::query_response::QueryResponse;
        // MS-TDS 2.2.7.4, 2.2.7.20 and 2.2.7.6: metadata, row and DONE.
        assert_eq!(
            build_query_result(&QueryResponse::select_one()).as_ref(),
            [
                0x04, 0x01, 0x00, 0x27, 0x00, 0x00, 0x01, 0x00, 0x81, 0x01, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x01, 0x00, 0x26, 0x04, 0x00, 0xd1, 0x04, 0x01, 0x00, 0x00, 0x00, 0xfd, 0x00,
                0x00, 0xc1, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]
        );
    }

    #[test]
    fn column_name_length_counts_utf16_units() {
        use crate::query_response::{ColumnDefinition, QueryResponse, SqlDataType};

        // MS-TDS 2.2.7.4: column names use B_VARCHAR.
        let response = QueryResponse::new(
            vec![ColumnDefinition::new("\u{1f4a1}", SqlDataType::Int)],
            Vec::new(),
        );
        assert_eq!(
            build_query_result(&response).as_ref(),
            [
                0x04, 0x01, 0x00, 0x25, 0x00, 0x00, 0x01, 0x00, 0x81, 0x01, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x01, 0x00, 0x26, 0x04, 0x02, 0x3d, 0xd8, 0xa1, 0xdc, 0xfd, 0x00, 0x00, 0xc1,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]
        );
        for (name, expected) in [
            ("", &[0][..]),
            ("\u{e9}", &[1, 0xe9, 0][..]),
            ("A\u{1f4a1}", &[3, 0x41, 0, 0x3d, 0xd8, 0xa1, 0xdc][..]),
        ] {
            let response = QueryResponse::new(
                vec![ColumnDefinition::new(name, SqlDataType::Int)],
                Vec::new(),
            );
            let packet = build_query_result(&response);
            assert_eq!(&packet[19..packet.len() - 13], expected);
        }
    }

    #[test]
    fn string_column_metadata_carries_the_sql_latin1_collation() {
        use crate::query_response::{ColumnDefinition, QueryResponse, SqlDataType};

        // MS-TDS 2.2.7.4; the collation and the "bar" name follow the MS-TDS 4.7
        // SQL Batch Server Response, whose column is a BIGVARCHR (0xA7).
        for (data_type, type_info) in [
            (SqlDataType::VarCharMax, [0xa7, 0xff, 0xff]),
            (SqlDataType::NVarChar, [0xe7, 0x40, 0x1f]),
            (SqlDataType::NVarCharMax, [0xe7, 0xff, 0xff]),
        ] {
            let response =
                QueryResponse::new(vec![ColumnDefinition::new("bar", data_type)], Vec::new());
            let mut expected = vec![0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00];
            expected.extend(type_info);
            expected.extend([
                0x09, 0x04, 0xd0, 0x00, 0x34, 0x03, b'b', 0x00, b'a', 0x00, b'r', 0x00,
            ]);
            let packet = build_query_result(&response);
            assert_eq!(&packet[8..8 + expected.len()], expected, "{data_type:?}");
        }
    }

    #[test]
    fn login_ack_and_envchanges_have_fixed_wire_bytes() {
        // MS-TDS 2.2.7.14 and 2.2.7.9; the SQL Collation ENVCHANGE
        // (E3 08 00 07 05 09 04 D0 00 34 00) is copied from the MS-TDS 4.4
        // Login Response example.
        assert_eq!(
            build_login_ack().as_ref(),
            [
                0xad, 0x24, 0x00, 0x01, 0x74, 0x00, 0x00, 0x04, 0x0d, b'M', 0x00, b'o', 0x00, b'c',
                0x00, b'k', 0x00, b'T', 0x00, b'd', 0x00, b's', 0x00, b'S', 0x00, b'e', 0x00, b'r',
                0x00, b'v', 0x00, b'e', 0x00, b'r', 0x00, 0x10, 0x00, 0x00, 0x00, 0xe3, 0x08, 0x00,
                0x07, 0x05, 0x09, 0x04, 0xd0, 0x00, 0x34, 0x00, 0xe3, 0x0f, 0x00, 0x01, 0x06, b'm',
                0x00, b'a', 0x00, b's', 0x00, b't', 0x00, b'e', 0x00, b'r', 0x00, 0x00, 0xe3, 0x13,
                0x00, 0x04, 0x04, b'4', 0x00, b'0', 0x00, b'9', 0x00, b'6', 0x00, 0x04, b'4', 0x00,
                b'0', 0x00, b'9', 0x00, b'6', 0x00,
            ]
        );
    }

    #[test]
    fn info_and_routing_have_fixed_wire_bytes() {
        // MS-TDS 2.2.7.13 (INFO) and 2.2.7.9 (routing ENVCHANGE).
        let info = crate::query_response::InfoMessage::new(0x0102_0304, 5, "Hi");
        assert_eq!(
            build_info_token(&info).as_ref(),
            [
                0xab, 0x12, 0x00, 0x04, 0x03, 0x02, 0x01, 0x01, 0x05, 0x02, 0x00, b'H', 0x00, b'i',
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]
        );
        assert_eq!(
            build_routing_envchange_token("srv", 1433).as_ref(),
            [
                0xe3, 0x10, 0x00, 0x14, 0x0b, 0x00, 0x00, 0x99, 0x05, 0x03, 0x00, b's', 0x00, b'r',
                0x00, b'v', 0x00, 0x00, 0x00,
            ]
        );
        let mut unicode = crate::query_response::InfoMessage::new(1, 5, "\u{1f4a1}");
        unicode.server_name = "\u{1f642}".to_string();
        unicode.proc_name = "\u{e9}".to_string();
        unicode.line_number = 3;
        assert_eq!(
            build_info_token(&unicode).as_ref(),
            [
                0xab, 0x18, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x05, 0x02, 0x00, 0x3d, 0xd8, 0xa1,
                0xdc, 0x02, 0x3d, 0xd8, 0x42, 0xde, 0x01, 0xe9, 0x00, 0x03, 0x00, 0x00, 0x00,
            ]
        );
    }

    #[test]
    fn error_response_has_little_endian_length_and_utf16_character_count() {
        // MS-TDS 2.2.7.10 and 2.2.7.6.
        assert_eq!(
            build_error_response("\u{e9}\u{1f4a1}").as_ref(),
            [
                0x04, 0x01, 0x00, 0x2c, 0x00, 0x00, 0x01, 0x00, 0xaa, 0x14, 0x00, 0x50, 0xc3, 0x00,
                0x00, 0x01, 0x10, 0x03, 0x00, 0xe9, 0x00, 0x3d, 0xd8, 0xa1, 0xdc, 0x00, 0x00, 0x01,
                0x00, 0x00, 0x00, 0xfd, 0x02, 0x00, 0xc1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00,
            ]
        );
    }

    #[test]
    fn sql_batch_rejects_invalid_header_lengths_and_truncated_utf16() {
        // MS-TDS 2.2.5.3 and 2.2.6.7.
        for invalid in [
            &[0x00, 0x00, 0x00, 0x00, b'S', 0x00][..],
            &[0x03, 0x00, 0x00, 0x00, b'S', 0x00][..],
            &[0x07, 0x00, 0x00, 0x00, b'S', 0x00][..],
        ] {
            assert!(matches!(
                parse_sql_batch(invalid),
                Err(ProtocolError::Protocol(message)) if message == "Invalid ALL_HEADERS length"
            ));
        }
        assert!(matches!(
            parse_sql_batch(&[0x04, 0x00, 0x00, 0x00, b'S', 0x00, 0xff]),
            Err(ProtocolError::Protocol(message)) if message == "Invalid UTF-16 in SQL batch"
        ));
        assert!(matches!(
            parse_sql_batch(&[0x04, 0x00, 0x00, 0x00, 0x00, 0xd8]),
            Err(ProtocolError::Protocol(message)) if message == "Invalid UTF-16 in SQL batch"
        ));
        assert_eq!(
            parse_sql_batch(&[
                0x04, 0x00, 0x00, 0x00, b' ', 0x00, b'S', 0x00, b'E', 0x00, b'L', 0x00, b'E', 0x00,
                b'C', 0x00, b'T', 0x00, b' ', 0x00, b'1', 0x00, b' ', 0x00,
            ])
            .unwrap(),
            "SELECT 1"
        );
    }

    #[test]
    fn query_response_fragments_only_after_advertised_packet_limit() {
        use crate::query_response::{
            ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType,
        };

        for (characters, frames) in [(2027, 1), (2028, 2)] {
            let response = QueryResponse::new(
                vec![ColumnDefinition::new("", SqlDataType::NVarChar)],
                vec![Row::new(vec![ColumnValue::NVarChar(
                    "x".repeat(characters),
                )])],
            );
            let packet = build_query_result(&response);
            let mut chunks = packet.chunks(4096);
            assert_eq!(chunks.len(), frames);
            let first = chunks.next().unwrap();
            assert_eq!(
                &first[..8],
                &[4, u8::from(frames == 1), 0x10, 0, 0, 0, 1, 0]
            );
            let mut payload = first[8..].to_vec();
            if frames == 2 {
                let last = chunks.next().unwrap();
                assert_eq!(last, &[4, 1, 0, 10, 0, 0, 2, 0, 0, 0]);
                payload.extend_from_slice(&last[8..]);
            }
            assert_eq!(
                &payload[payload.len() - 13..],
                &[0xfd, 0, 0, 0xc1, 0, 1, 0, 0, 0, 0, 0, 0, 0]
            );
        }
    }

    #[test]
    fn large_response_keeps_payload_and_wraps_packet_id() {
        let payload: Vec<u8> = (0..4088 * 256 + 3).map(|i| (i % 251) as u8).collect();
        let wire = frame_message(
            PacketType::TabularResult,
            BytesMut::from(payload.as_slice()),
        );
        assert_eq!(wire.len(), 4096 * 256 + 11);
        assert_eq!(&wire[4096 * 255..][..8], &[4, 0, 0x10, 0, 0, 0, 0, 0]);
        assert_eq!(&wire[4096 * 256..][..8], &[4, 1, 0, 11, 0, 0, 1, 0]);
        for (packet, expected) in wire.chunks(4096).zip(payload.chunks(4088)) {
            assert_eq!(&packet[8..], expected);
        }
    }

    /// The debug gate fails a response with any packet above the granted
    /// size, wherever in the response it is, and stops quietly at a packet it
    /// cannot frame.
    #[cfg(debug_assertions)]
    #[test]
    fn every_packet_of_a_response_must_fit_the_granted_size() {
        let packet = |length: usize| {
            let mut packet = vec![0x04, 0x00];
            packet.extend_from_slice(&(length as u16).to_be_bytes());
            packet.extend_from_slice(&[0, 0, 1, 0]);
            packet.resize(length, 0);
            packet
        };
        let full = packet(MAX_PACKET_SIZE);
        let oversized = packet(MAX_PACKET_SIZE + 1);
        for (case, wire, fits) in [
            ("a full packet", full.clone(), true),
            ("an oversized packet", oversized.clone(), false),
            (
                "an oversized packet after a full one",
                [&full[..], &oversized].concat(),
                false,
            ),
            (
                "an oversized packet after a payload-free one",
                [&packet(PACKET_HEADER_SIZE)[..], &oversized].concat(),
                false,
            ),
            (
                "a packet cut short after a full one",
                [&full[..], &packet(64)[..32]].concat(),
                true,
            ),
        ] {
            match std::panic::catch_unwind(|| debug_assert_packets_fit(&wire)) {
                Ok(()) => assert!(fits, "{case}: no failure"),
                Err(panic) => {
                    let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
                    assert!(
                        !fits && message.contains("above the 4096 bytes it granted"),
                        "{case}: {message}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_routing_envchange_token() {
        let token = build_routing_envchange_token("sqlserver.database.windows.net", 1433);

        // Token should start with EnvChange token type (0xE3)
        assert_eq!(token[0], TokenType::EnvChange as u8);

        // Followed by length (u16 LE), then subtype (0x14 = 20)
        assert_eq!(token[3], ENVCHANGE_ROUTING);

        // Should have reasonable length
        assert!(token.len() > 10);
    }

    #[test]
    fn test_routing_response() {
        let response = build_routing_response("sqlserver.database.windows.net", 1433);

        // Should be a complete TDS packet
        assert!(response.len() >= PACKET_HEADER_SIZE);

        // First byte should be packet type (TabularResult = 0x04)
        assert_eq!(response[0], PacketType::TabularResult as u8);

        // [MS-TDS] 2.2.7.9: LOGINACK, then the routing EnvChange.
        assert_eq!(
            response,
            routing_packet(&[
                &build_login_ack(),
                &build_routing_envchange_token("sqlserver.database.windows.net", 1433),
            ])
        );
    }

    /// A login response packet carrying `tokens`, then DONE.
    fn routing_packet(tokens: &[&BytesMut]) -> BytesMut {
        let mut body = BytesMut::new();
        for token in tokens {
            body.extend_from_slice(token);
        }
        body.extend_from_slice(&build_done_token(0));
        frame_message(PacketType::TabularResult, body)
    }

    #[test]
    fn test_enhanced_routing_envchange_token() {
        let token = build_enhanced_routing_envchange_token("srv", 1433, "db");
        let routing_data = [
            0x00, // TCP
            0x99, 0x05, // port 1433
            0x03, 0x00, b's', 0, b'r', 0, b'v', 0, // AlternateServer
            0x02, 0x00, b'd', 0, b'b', 0, // AlternateDatabase
        ];
        let mut expected = vec![TokenType::EnvChange as u8];
        expected.extend_from_slice(&((1 + 2 + routing_data.len() + 2) as u16).to_le_bytes());
        expected.push(ENVCHANGE_ENHANCED_ROUTING);
        expected.extend_from_slice(&(routing_data.len() as u16).to_le_bytes());
        expected.extend_from_slice(&routing_data);
        expected.extend_from_slice(&[0, 0]); // empty old value
        assert_eq!(token.as_ref(), expected.as_slice());
    }

    #[test]
    fn test_enhanced_routing_response_places_the_acknowledgement() {
        let ack = build_feature_ext_ack_enhanced_routing(1);
        assert_eq!(ack.as_ref(), [0xAE, 0x0F, 1, 0, 0, 0, 1, 0xFF]);
        let routing = build_enhanced_routing_envchange_token("srv", 1433, "db");
        let position = |response: &BytesMut, needle: &[u8]| {
            response
                .windows(needle.len())
                .position(|window| window == needle)
        };

        let after = build_routing_login_response("srv", 1433, &[Some("db")], true, Some(1), false);
        assert!(position(&after, &routing) < position(&after, &ack));
        let before = build_routing_login_response("srv", 1433, &[Some("db")], true, Some(1), true);
        assert!(position(&before, &ack) < position(&before, &routing));
        let without = build_routing_login_response("srv", 1433, &[Some("db")], true, None, false);
        assert!(position(&without, &routing).is_some());
        assert_eq!(position(&without, &ack), None);
    }

    #[test]
    fn test_routing_login_response_models_malformed_servers() {
        let ack = build_feature_ext_ack_enhanced_routing(1);
        let plain = build_routing_envchange_token("srv", 1433);
        let enhanced = build_enhanced_routing_envchange_token("srv", 1433, "db");

        assert_eq!(
            build_routing_login_response("srv", 1433, &[Some("db")], false, Some(1), true),
            routing_packet(&[&ack, &enhanced])
        );
        assert_eq!(
            build_routing_login_response("srv", 1433, &[Some("db"), None], true, None, false),
            routing_packet(&[&build_login_ack(), &enhanced, &plain])
        );
    }

    #[test]
    fn test_parse_login7_database_and_feature_ids() {
        let database: Vec<u8> = "routed_db"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut payload = BytesMut::zeroed(94);
        payload[27] = 0x10; // OptionFlags3 (FeatureExt bit)
        payload[56] = 94; // FeatureExt table entry -> DWORD at offset 94
        payload[68..70].copy_from_slice(&98u16.to_le_bytes()); // ibDatabase
        payload[70..72].copy_from_slice(&9u16.to_le_bytes()); // cchDatabase
        payload.put_u32_le(98 + database.len() as u32); // feature data follows the database
        payload.put_slice(&database);
        payload.put_u8(FEATURE_EXT_ENHANCED_ROUTING);
        payload.put_u32_le(0);
        payload.put_u8(FEATURE_EXT_DATA_CLASSIFICATION);
        payload.put_u32_le(1);
        payload.put_u8(2);
        payload.put_u8(FEATURE_EXT_TERMINATOR);

        let parsed = parse_login7_auth(&payload);
        assert_eq!(parsed.database.as_deref(), Some("routed_db"));
        assert_eq!(
            parsed.feature_ids,
            [
                FEATURE_EXT_ENHANCED_ROUTING,
                FEATURE_EXT_DATA_CLASSIFICATION
            ]
        );
    }

    #[test]
    fn test_parse_login7_user_agent() {
        let user_agent = "TestAgent";
        let utf16_bytes: Vec<u8> = user_agent
            .encode_utf16()
            .flat_map(|ch| ch.to_le_bytes().into_iter())
            .collect();

        let mut payload = BytesMut::zeroed(100);

        // OptionFlags3 at byte 27: set FeatureExt bit (0x10)
        payload[27] = 0x10;

        // FeatureExt table entry at bytes 56-57 (points to offset 60)
        payload[56] = 60;
        payload[57] = 0;

        // DWORD at byte 60 pointing to the actual feature data at byte 64
        payload[60..64].copy_from_slice(&64u32.to_le_bytes());

        // Truncate the buffer at 64 so we can append the feature bytes directly
        payload.truncate(64);

        // Append UserAgent feature
        payload.put_u8(FEATURE_EXT_USER_AGENT); // 0x10
        payload.put_u32_le(utf16_bytes.len() as u32);
        payload.put_slice(&utf16_bytes);
        payload.put_u8(FEATURE_EXT_TERMINATOR); // 0xFF

        let result = parse_login7_auth(&payload);
        assert_eq!(
            result
                .user_agent
                .expect("user agent should be parsed from the feature extension"),
            "TestAgent"
        );
    }

    /// A DML answer is a lone final DONE: `DONE_COUNT`, the UPDATE statement
    /// token and the row count (MS-TDS 2.2.7.6).
    #[test]
    fn test_update_count_response_is_a_final_done_with_its_count() {
        let packet = build_update_count_response(3);
        assert_eq!(packet[1] & 0x01, 0x01, "EOM");
        assert_eq!(
            &packet[PACKET_HEADER_SIZE..],
            [0xFD, 0x10, 0x00, 0xC5, 0x00, 3, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn test_env_changes_precede_the_response_database_first() {
        let packet = prepend_env_changes(build_update_count_response(1), Some("db"), Some("Ab"));
        assert_eq!(
            &packet[PACKET_HEADER_SIZE..],
            [
                0xE3, 0x07, 0x00, 0x01, 0x02, b'd', 0, b'b', 0, 0x00, // Database
                0xE3, 0x07, 0x00, 0x02, 0x02, b'A', 0, b'b', 0, 0x00, // Language
                0xFD, 0x10, 0x00, 0xC5, 0x00, 1, 0, 0, 0, 0, 0, 0, 0,
            ]
        );
        assert_eq!(
            u16::from_be_bytes([packet[2], packet[3]]) as usize,
            packet.len()
        );
        let unchanged = build_update_count_response(1);
        assert_eq!(
            prepend_env_changes(unchanged.clone(), None, None),
            unchanged
        );
    }

    /// The Database `ENVCHANGE` goes ahead of a response of any size: one
    /// spanning packets keeps all of its payload, and a payload-free one gets
    /// the token. A response the walk cannot frame is returned unchanged.
    #[test]
    fn database_change_precedes_a_response_of_any_size() {
        let database = [0xE3, 0x07, 0x00, 0x01, 0x02, b'd', 0, b'b', 0, 0x00];
        let long: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();
        let framed = |payload: &[u8]| frame_message(PacketType::TabularResult, payload.into());
        for (case, payload) in [
            ("two packets", &long[..]),
            ("a payload-free packet", &[][..]),
        ] {
            assert_eq!(
                test_oracle::message_payload(&prepend_database_change(framed(payload), "db")),
                [&database[..], payload].concat(),
                "{case}"
            );
        }
        let mut cut_short = framed(&long);
        cut_short.truncate(MAX_PACKET_SIZE + 100);
        let short_header = BytesMut::from(&[0x04, 0x01, 0x00][..]);
        for (case, packets) in [
            ("a packet cut short", cut_short),
            ("half a header", short_header),
        ] {
            assert_eq!(
                prepend_database_change(packets.clone(), "db"),
                packets,
                "{case}"
            );
        }
    }

    #[test]
    fn test_parse_login7_data_classification_and_ack() {
        let mut payload = BytesMut::zeroed(64);
        payload[27] = 0x10; // OptionFlags3 (FeatureExt bit)
        payload[56] = 60; // FeatureExt table entry -> offset 60
        payload[60..64].copy_from_slice(&64u32.to_le_bytes());
        payload.put_u8(FEATURE_EXT_DATA_CLASSIFICATION);
        payload.put_u32_le(1);
        payload.put_u8(2);
        payload.put_u8(FEATURE_EXT_TERMINATOR);

        assert_eq!(
            parse_login7_auth(&payload).data_classification_version,
            Some(2)
        );
        assert_eq!(
            build_feature_ext_ack_data_classification(2).as_ref(),
            [0xAE, 0x09, 2, 0, 0, 0, 2, 1, 0xFF]
        );
    }

    /// Each `SessionRecoveryData` block is `Length` (excluding itself),
    /// `RecoveryDatabase`, `RecoveryCollation`, `RecoveryLanguage`, then state;
    /// a database kept from the initial block has length 0 (MS-TDS 2.2.6.4).
    #[test]
    fn test_parse_login7_session_recovery_database() {
        fn login(feature_data: &[u8]) -> BytesMut {
            let mut payload = BytesMut::zeroed(64);
            payload[27] = 0x10; // OptionFlags3 (FeatureExt bit)
            payload[56] = 60; // FeatureExt table entry -> offset 60
            payload[60..64].copy_from_slice(&64u32.to_le_bytes());
            payload.put_u8(FEATURE_EXT_SESSION_RECOVERY);
            payload.put_u32_le(feature_data.len() as u32);
            payload.put_slice(feature_data);
            payload.put_u8(FEATURE_EXT_TERMINATOR);
            payload
        }
        fn block(database: &str) -> Vec<u8> {
            let units: Vec<u8> = database.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let mut content = vec![(units.len() / 2) as u8];
            content.extend(units);
            content.extend([0, 0]); // empty collation and language, no state
            let mut block = (content.len() as u32).to_le_bytes().to_vec();
            block.extend(content);
            block
        }
        let moved = [block("master"), block("tempdb")].concat();
        let kept = [block("master"), block("")].concat();
        let mut empty_second = [block("master"), block("tempdb")].concat();
        let second_len_at = block("master").len();
        empty_second[second_len_at..second_len_at + 4].copy_from_slice(&0u32.to_le_bytes());
        let mut truncated_second = [block("master"), block("tempdb")].concat();
        truncated_second[second_len_at..second_len_at + 4].copy_from_slice(&100u32.to_le_bytes());
        let mut short_second = [block("master"), block("tempdb")].concat();
        short_second[second_len_at..second_len_at + 4].copy_from_slice(&3u32.to_le_bytes());
        let truncated_first = [100u32.to_le_bytes().to_vec(), block("tempdb")].concat();

        let cases = [
            ("moved", moved.as_slice(), true, Some("tempdb")),
            ("kept", kept.as_slice(), true, None),
            (
                "empty second block length",
                empty_second.as_slice(),
                true,
                None,
            ),
            (
                "truncated second block length",
                truncated_second.as_slice(),
                true,
                None,
            ),
            (
                "second block shorter than database",
                short_second.as_slice(),
                true,
                None,
            ),
            (
                "truncated first block",
                truncated_first.as_slice(),
                true,
                None,
            ),
            ("empty feature data", &[][..], false, None),
        ];
        for (case, feature_data, carries_session_state, database) in cases {
            assert_eq!(
                parse_login7(&login(feature_data)).1,
                SessionRecoveryRequest {
                    carries_session_state,
                    database: database.map(str::to_string),
                },
                "{case}"
            );
        }
    }

    /// Each set gets its own classification bytes, and every DONE but the
    /// last carries DONE_MORE so the client keeps reading.
    #[test]
    fn build_query_results_chains_result_sets_with_done_more() {
        let empty = crate::query_response::QueryResponse::new(Vec::new(), Vec::new());
        let packet = build_query_results(
            &empty,
            &[0xA3, 0xAA],
            &[crate::query_response::ResultSetResponse::new(
                empty.clone(),
                Vec::new(),
            )],
            &[],
        );

        let done = |status: u8| {
            let mut token = vec![TokenType::Done as u8, status, 0, 0xC1, 0];
            token.extend_from_slice(&[0; 8]);
            token
        };
        let mut expected = vec![TokenType::ColMetadata as u8, 0, 0, 0xA3, 0xAA];
        expected.extend(done(0x01));
        expected.extend([TokenType::ColMetadata as u8, 0, 0]);
        expected.extend(done(0x00));
        assert_eq!(&packet[PACKET_HEADER_SIZE..], expected.as_slice());
    }

    #[test]
    fn test_parse_login7_odd_length_user_agent() {
        let mut payload = BytesMut::zeroed(100);
        payload[27] = 0x10; // OptionFlags3 (FeatureExt bit)
        payload[56] = 60; // Option offset
        payload[57] = 0;
        payload[60..64].copy_from_slice(&64u32.to_le_bytes()); // Feature offset
        payload.truncate(64);

        // FeatureId (1 byte) = 2 (UserAgent)
        // FeatureDataLen (4 bytes) = 5 (odd length)
        // FeatureData (5 bytes) = [1, 2, 3, 4, 5]
        payload.put_u8(FEATURE_EXT_USER_AGENT); // 2
        payload.put_u32_le(5);
        payload.put_slice(&[1, 2, 3, 4, 5]);
        payload.put_u8(FEATURE_EXT_TERMINATOR); // 0xFF

        let result = parse_login7_auth(&payload);
        assert_eq!(result.user_agent, None);
    }

    #[test]
    fn test_parse_transaction_manager_request() {
        // ALL_HEADERS block: u32 LE length (covers itself), then RequestType u16 LE.
        let mut body = BytesMut::new();
        let all_headers_len: u32 = 18;
        body.put_u32_le(all_headers_len);
        body.put_slice(&vec![0u8; all_headers_len as usize - 4]);
        body.put_u16_le(TM_BEGIN_XACT);

        assert_eq!(
            parse_transaction_manager_request(&body),
            Some(TM_BEGIN_XACT)
        );
    }

    #[test]
    fn test_parse_transaction_manager_request_too_short() {
        assert_eq!(parse_transaction_manager_request(&[0u8; 2]), None);

        // Declares a header length but the RequestType is missing.
        let mut body = BytesMut::new();
        body.put_u32_le(8);
        body.put_slice(&[0u8; 4]);
        assert_eq!(parse_transaction_manager_request(&body), None);
    }

    #[test]
    fn test_build_transaction_manager_response_begin() {
        let tokens = build_transaction_manager_response(TM_BEGIN_XACT);

        // Starts with an EnvChange token whose sub-type is Begin (8).
        assert_eq!(tokens[0], TokenType::EnvChange as u8);
        let payload_len = u16::from_le_bytes([tokens[1], tokens[2]]) as usize;
        assert_eq!(tokens[3], 8);

        // A Done token follows the EnvChange block.
        let done_start = 3 + payload_len;
        assert_eq!(tokens[done_start], TokenType::Done as u8);
    }

    #[test]
    fn test_build_transaction_manager_response_commit_and_rollback() {
        for (req, sub_type) in [(TM_COMMIT_XACT, 9u8), (TM_ROLLBACK_XACT, 10u8)] {
            let tokens = build_transaction_manager_response(req);
            assert_eq!(tokens[0], TokenType::EnvChange as u8);
            assert_eq!(tokens[3], sub_type);
        }
    }

    /// `TM_COMMIT_ERROR_KEY` answers only a COMMIT, with the error SQL Server
    /// sends when no transaction is active (3902), and
    /// `TM_BEGIN_COMPLETION_DELAY_KEY` holds back only a BEGIN that is not
    /// refused, since a refused one begins nothing.
    #[test]
    fn transaction_manager_keys_shape_only_the_requests_they_name() {
        use crate::query_response::QueryResponse;
        let delay = Duration::from_millis(300);
        let mut registry = QueryRegistry::new();
        registry.register(
            TM_COMMIT_ERROR_KEY,
            QueryResponse::new(Vec::new(), Vec::new()),
        );
        registry.register(
            TM_BEGIN_COMPLETION_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(delay),
        );
        for (case, step, names, completion_delay) in [
            ("COMMIT", "COMMIT", ["ERROR 3902", "DONE"], None),
            ("COMMIT +nt", "COMMIT +nt", ["ERROR 3902", "DONE"], None),
            (
                "COMMIT beside pending",
                "!COMMIT",
                ["ERROR 3902", "DONE"],
                None,
            ),
            (
                "COMMIT +nt beside pending",
                "!COMMIT +nt",
                ["ERROR 3902", "DONE"],
                None,
            ),
            ("ROLLBACK", "ROLLBACK", ["ENVCHANGE 10", "DONE"], None),
            ("BEGIN", "BEGIN", ["ENVCHANGE 8", "DONE"], Some(delay)),
            ("refused BEGIN", "!BEGIN", ["ERROR 3988", "DONE"], None),
        ] {
            let mut tx_names = TransactionNames::default();
            let (pending, request_type, body) = tm_step(step);
            let how = tx_names.decide(&registry, request_type, &body, pending);
            let flags = parse_transaction_manager_flags(&body);
            let answer = answer_transaction_manager_request(&registry, request_type, flags, &how);
            assert_eq!(test_oracle::token_names(&answer.tokens), names, "{case}");
            assert_eq!(answer.completion_delay, completion_delay, "{case}");
            let status = if names[0].starts_with("ERROR") { 2 } else { 0 };
            assert!(
                answer
                    .tokens
                    .ends_with(&[0xFD, status, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
                "{case}"
            );
            if request_type == TM_COMMIT_XACT {
                assert_eq!(
                    answer.tokens,
                    build_commit_without_transaction_tokens(),
                    "{case}: 3902 wire bytes must match build_commit_without_transaction_tokens"
                );
            }
        }

        // An injected 3902 on COMMIT with fBeginXact must not install the
        // restart name or wipe prior tracked names.
        for with_prior_tx in [false, true] {
            let mut tx_names = TransactionNames::default();
            if with_prior_tx {
                for setup in ["BEGIN t", "SAVE sp"] {
                    let (pending, request_type, body) = tm_step(setup);
                    tx_names.decide(&registry, request_type, &body, pending);
                }
            }
            let (pending, request_type, body) = tm_step("COMMIT +nt");
            let how = tx_names.decide(&registry, request_type, &body, pending);
            let flags = parse_transaction_manager_flags(&body);
            let answer = answer_transaction_manager_request(&registry, request_type, flags, &how);
            assert_eq!(
                test_oracle::token_names(&answer.tokens),
                ["ERROR 3902", "DONE"],
                "with_prior_tx={with_prior_tx}"
            );
            let (_, rb_type, rb_nt) = tm_step("ROLLBACK nt");
            let rb_how = tx_names.decide(&registry, rb_type, &rb_nt, false);
            let rb_answer =
                answer_transaction_manager_request(&registry, rb_type, Some(0), &rb_how);
            assert_eq!(
                test_oracle::token_names(&rb_answer.tokens),
                ["ERROR 6401", "DONE"],
                "refused COMMIT +nt must not install restart name nt (with_prior_tx={with_prior_tx})"
            );
            if with_prior_tx {
                let (_, rb_type, rb_sp) = tm_step("ROLLBACK sp");
                let sp_how = tx_names.decide(&registry, rb_type, &rb_sp, false);
                assert!(
                    matches!(sp_how, TmAnswer::ToSavepoint),
                    "refused COMMIT +nt must preserve prior savepoint sp"
                );
                let (_, rb_type, rb_t) = tm_step("ROLLBACK t");
                let t_how = tx_names.decide(&registry, rb_type, &rb_t, false);
                assert!(
                    matches!(t_how, TmAnswer::Run),
                    "refused COMMIT +nt must preserve prior transaction name t"
                );
            }
        }
    }

    /// A step `"[!]VERB [NAME] [+NEXT]"`: `!` sends it beside another MARS
    /// session's pending request, `+NEXT` sets `fBeginXact` with that
    /// `BEGIN_XACT_NAME`. A BEGIN carries descriptor 0, anything else 1.
    fn tm_step(step: &str) -> (bool, u16, Vec<u8>) {
        let b_varbyte = |text: &str| {
            let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            [vec![bytes.len() as u8], bytes].concat()
        };
        let mut words = step.trim_start_matches('!').split(' ');
        let verb = words.next().unwrap();
        let (mut name, mut next) = ("", None);
        for word in words {
            match word.strip_prefix('+') {
                Some(begun) => next = Some(begun),
                None => name = word,
            }
        }
        let (request_type, payload) = match verb {
            "BEGIN" => (TM_BEGIN_XACT, [vec![0], b_varbyte(name)].concat()),
            "SAVE" => (TM_SAVE_XACT, b_varbyte(name)),
            "COMMIT" | "ROLLBACK" => {
                let flags = next.map_or(vec![0], |begun| [vec![1, 0], b_varbyte(begun)].concat());
                let request_type = if verb == "COMMIT" {
                    TM_COMMIT_XACT
                } else {
                    TM_ROLLBACK_XACT
                };
                (request_type, [b_varbyte(name), flags].concat())
            }
            _ => unreachable!("{step}"),
        };
        let mut body = [22u32.to_le_bytes(), 18u32.to_le_bytes()].concat();
        body.extend(2u16.to_le_bytes());
        body.extend(u64::from(request_type != TM_BEGIN_XACT).to_le_bytes());
        body.extend(1u32.to_le_bytes());
        body.extend(request_type.to_le_bytes());
        body.extend(payload);
        (step.starts_with('!'), request_type, body)
    }

    /// Each sequence replays a probe against SQL Server 2025 LocalDB 17.0.4025.3
    /// over raw TDS 7.4 without MARS, and each step expects the tokens it answered
    /// (docs/protocols/spec-ambiguities.md, MS-TDS 2.2.6.9 and 2.2.5.3.2). For `!`
    /// steps, `System.Data.SqlClient` over MARS showed only the error number or
    /// success, so their tokens follow the raw answers.
    #[test]
    fn transaction_names_resolve_rollbacks_as_sql_server_2025() {
        const BEGUN: &str = "ENVCHANGE 8, DONE";
        const ENDED: &str = "ENVCHANGE 10, DONE";
        const KEPT: &str = "DONE";
        const UNKNOWN: &str = "ERROR 6401, DONE";
        const PENDING: &str = "ERROR 3981, ENVCHANGE 10, DONE";
        let registry = QueryRegistry::new();
        for (case, steps) in [
            (
                "rollback to a savepoint keeps the transaction and uses up the savepoint",
                &[
                    ("BEGIN", BEGUN),
                    ("SAVE sp", KEPT),
                    ("ROLLBACK sp", KEPT),
                    ("ROLLBACK sp", UNKNOWN),
                    ("ROLLBACK", ENDED),
                ][..],
            ),
            (
                "a reused name rolls back to the latest, then the one before",
                &[
                    ("BEGIN", BEGUN),
                    ("SAVE sp", KEPT),
                    ("SAVE sp", KEPT),
                    ("ROLLBACK sp", KEPT),
                    ("ROLLBACK sp", KEPT),
                    ("ROLLBACK sp", UNKNOWN),
                    ("ROLLBACK", ENDED),
                ],
            ),
            (
                "a reused name keeps the savepoints before its latest",
                &[
                    ("BEGIN", BEGUN),
                    ("SAVE sp", KEPT),
                    ("SAVE b", KEPT),
                    ("SAVE sp", KEPT),
                    ("ROLLBACK sp", KEPT),
                    ("ROLLBACK b", KEPT),
                    ("ROLLBACK sp", KEPT),
                    ("ROLLBACK", ENDED),
                ],
            ),
            (
                "later savepoints are discarded",
                &[
                    ("BEGIN", BEGUN),
                    ("SAVE a", KEPT),
                    ("SAVE b", KEPT),
                    ("ROLLBACK a", KEPT),
                    ("ROLLBACK b", UNKNOWN),
                    ("ROLLBACK", ENDED),
                ],
            ),
            (
                "savepoints match in any case",
                &[("BEGIN", BEGUN), ("SAVE sp", KEPT), ("ROLLBACK SP", KEPT)],
            ),
            (
                "the transaction's name matches exactly",
                &[
                    ("BEGIN t", BEGUN),
                    ("ROLLBACK T", UNKNOWN),
                    ("ROLLBACK t", ENDED),
                ],
            ),
            (
                "an unknown name keeps the transaction",
                &[
                    ("BEGIN t", BEGUN),
                    ("ROLLBACK zz", UNKNOWN),
                    ("ROLLBACK", ENDED),
                ],
            ),
            (
                "a savepoint wins over the transaction's name until used up",
                &[
                    ("BEGIN t", BEGUN),
                    ("SAVE t", KEPT),
                    ("ROLLBACK t", KEPT),
                    ("ROLLBACK t", ENDED),
                ],
            ),
            (
                "COMMIT forgets savepoints",
                &[
                    ("BEGIN", BEGUN),
                    ("SAVE sp", KEPT),
                    ("COMMIT +nt", "ENVCHANGE 9, ENVCHANGE 8, DONE"),
                    ("ROLLBACK sp", UNKNOWN),
                    ("ROLLBACK", ENDED),
                ],
            ),
            (
                "a full ROLLBACK forgets savepoints",
                &[
                    ("BEGIN", BEGUN),
                    ("SAVE sp", KEPT),
                    ("ROLLBACK +nt", "ENVCHANGE 10, ENVCHANGE 8, DONE"),
                    ("ROLLBACK sp", UNKNOWN),
                    ("ROLLBACK", ENDED),
                ],
            ),
            (
                "COMMIT with fBeginXact names the next transaction",
                &[
                    ("BEGIN t", BEGUN),
                    ("COMMIT +nt", "ENVCHANGE 9, ENVCHANGE 8, DONE"),
                    ("ROLLBACK t", UNKNOWN),
                    ("ROLLBACK nt", ENDED),
                ],
            ),
            (
                "fBeginXact with an empty name leaves the next transaction unnamed",
                &[
                    ("BEGIN t", BEGUN),
                    ("COMMIT +", "ENVCHANGE 9, ENVCHANGE 8, DONE"),
                    ("ROLLBACK t", UNKNOWN),
                    ("ROLLBACK", ENDED),
                ],
            ),
            (
                "fBeginXact after a savepoint rollback fails and ends the transaction",
                &[
                    ("BEGIN", BEGUN),
                    ("SAVE sp", KEPT),
                    ("ROLLBACK sp +nt", "ERROR 3978, ENVCHANGE 10, DONE"),
                    ("BEGIN", BEGUN),
                    ("ROLLBACK sp", UNKNOWN),
                ],
            ),
            (
                "fBeginXact after a full rollback names the next transaction",
                &[
                    ("BEGIN", BEGUN),
                    ("ROLLBACK +nt", "ENVCHANGE 10, ENVCHANGE 8, DONE"),
                    ("SAVE sp", KEPT),
                    ("ROLLBACK nt", ENDED),
                ],
            ),
            (
                "fBeginXact does not rescue an unknown name",
                &[
                    ("BEGIN", BEGUN),
                    ("ROLLBACK zz +nt", UNKNOWN),
                    ("ROLLBACK", ENDED),
                ],
            ),
            (
                "beside a pending request, a savepoint rollback fails and ends the transaction",
                &[
                    ("BEGIN", BEGUN),
                    ("SAVE sp", KEPT),
                    ("!ROLLBACK sp", PENDING),
                    ("BEGIN", BEGUN),
                    ("ROLLBACK sp", UNKNOWN),
                ],
            ),
            (
                "beside a pending request, SAVE fails and ends the transaction",
                &[
                    ("BEGIN", BEGUN),
                    ("SAVE a", KEPT),
                    ("!SAVE b", PENDING),
                    ("BEGIN", BEGUN),
                    ("ROLLBACK a", UNKNOWN),
                ],
            ),
            (
                "beside a pending request, COMMIT fails and ends the transaction",
                &[
                    ("BEGIN t", BEGUN),
                    ("!COMMIT", PENDING),
                    ("BEGIN", BEGUN),
                    ("ROLLBACK t", UNKNOWN),
                ],
            ),
            (
                "beside a pending request, fBeginXact doesn't rescue COMMIT",
                &[("BEGIN", BEGUN), ("!COMMIT +nt", PENDING)],
            ),
            (
                "beside a pending request, a full ROLLBACK with fBeginXact begins nothing",
                &[
                    ("BEGIN", BEGUN),
                    ("!ROLLBACK +nt", "ENVCHANGE 10, ERROR 3988, DONE"),
                    ("BEGIN", BEGUN),
                    ("ROLLBACK nt", UNKNOWN),
                ],
            ),
            (
                "beside a pending request, a full ROLLBACK runs",
                &[("BEGIN", BEGUN), ("SAVE sp", KEPT), ("!ROLLBACK", ENDED)],
            ),
            (
                "beside a pending request, ROLLBACK naming the transaction runs",
                &[("BEGIN t", BEGUN), ("!ROLLBACK t", ENDED)],
            ),
            (
                "beside a pending request, an unknown name still gets 6401",
                &[
                    ("BEGIN t", BEGUN),
                    ("!ROLLBACK T", UNKNOWN),
                    ("!ROLLBACK zz", UNKNOWN),
                ],
            ),
            (
                "beside a pending request, an outer BEGIN fails",
                &[("!BEGIN", "ERROR 3988, DONE")],
            ),
        ] {
            let mut names = TransactionNames::default();
            for (step, expected) in steps {
                let (pending, request_type, body) = tm_step(step);
                let how = names.decide(&registry, request_type, &body, pending);
                let flags = parse_transaction_manager_flags(&body);
                let answer =
                    answer_transaction_manager_request(&registry, request_type, flags, &how);
                assert_eq!(
                    test_oracle::token_names(&answer.tokens).join(", "),
                    *expected,
                    "{case}: {step}"
                );
                // MS-TDS 2.2.7.6: Status, CurCmd 0xFD as SQL Server 2025 sends it, no rows.
                let status = if expected.contains("ERROR") { 2 } else { 0 };
                assert!(
                    answer
                        .tokens
                        .ends_with(&[0xFD, status, 0, 0xFD, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
                    "{case}: {step}"
                );
            }
        }

        // 3981 and 3978 end the transaction, after which SQL Server answers a
        // rollback with 3903, which the mock doesn't model; it still must not
        // roll back to a savepoint of the ended transaction.
        for ending in ["!ROLLBACK sp", "ROLLBACK sp +nt"] {
            let mut names = TransactionNames::default();
            for step in ["BEGIN", "SAVE sp", ending] {
                let (pending, request_type, body) = tm_step(step);
                names.decide(&registry, request_type, &body, pending);
            }
            let (_, request_type, body) = tm_step("ROLLBACK sp");
            assert!(
                matches!(
                    names.decide(&registry, request_type, &body, false),
                    TmAnswer::Fail { .. }
                ),
                "after {ending}"
            );
        }

        // 3981 states as measured: 1 for COMMIT, 2 for SAVE, 3 for a savepoint
        // rollback, with or without fBeginXact.
        for (step, expected) in [
            ("!COMMIT", 1),
            ("!COMMIT +nt", 1),
            ("!SAVE b", 2),
            ("!ROLLBACK sp", 3),
            ("!ROLLBACK sp +nt", 3),
        ] {
            let mut names = TransactionNames::default();
            for setup in ["BEGIN", "SAVE sp"] {
                let (pending, request_type, body) = tm_step(setup);
                names.decide(&registry, request_type, &body, pending);
            }
            let (pending, request_type, body) = tm_step(step);
            let how = names.decide(&registry, request_type, &body, pending);
            assert!(
                matches!(how, TmAnswer::Fail { ref error, state, .. }
                    if error.number == 3981 && state == expected),
                "{step}"
            );
            let answer = answer_transaction_manager_request(&registry, request_type, None, &how);
            // MS-TDS 2.2.7.10: TokenType, Length, Number, then State.
            assert_eq!(answer.tokens[7], expected, "{step}");
        }
    }

    #[test]
    fn test_build_transaction_manager_response_unknown() {
        // An unrecognized request type yields just a Done token (no EnvChange).
        let tokens = build_transaction_manager_response(0);
        assert_eq!(tokens[0], TokenType::Done as u8);
    }

    fn end_request(request_type: u16, flags: u8) -> BytesMut {
        let mut body = BytesMut::new();
        body.put_u32_le(4);
        body.put_u16_le(request_type);
        body.put_u8(0);
        body.put_u8(flags);
        body
    }

    #[test]
    fn test_parse_transaction_manager_flags() {
        for request_type in [TM_COMMIT_XACT, TM_ROLLBACK_XACT] {
            assert_eq!(
                parse_transaction_manager_flags(&end_request(request_type, 0x01)),
                Some(0x01)
            );
            assert_eq!(
                parse_transaction_manager_flags(&end_request(request_type, 0)),
                Some(0)
            );
        }
        assert_eq!(
            parse_transaction_manager_flags(&end_request(TM_BEGIN_XACT, 0x01)),
            None
        );
        assert_eq!(
            parse_transaction_manager_flags(&end_request(TM_COMMIT_XACT, 0)[..7]),
            None
        );
    }

    #[test]
    fn test_end_and_begin_answer_ends_then_begins() {
        let tokens = build_transaction_manager_response_for(TM_COMMIT_XACT, true);
        assert_eq!(tokens[0], TokenType::EnvChange as u8);
        assert_eq!(tokens[3], 9);
        let begin = 3 + usize::from(u16::from_le_bytes([tokens[1], tokens[2]]));
        assert_eq!(tokens[begin], TokenType::EnvChange as u8);
        assert_eq!(tokens[begin + 3], 8);
        assert_eq!(
            &tokens[begin + 5..begin + 13],
            &BEGIN_NEXT_XACT_DESCRIPTOR.to_le_bytes()
        );
        let done =
            begin + 3 + usize::from(u16::from_le_bytes([tokens[begin + 1], tokens[begin + 2]]));
        assert_eq!(tokens[done], TokenType::Done as u8);
    }

    #[test]
    fn test_build_leading_error_tokens_layout() {
        use crate::query_response::LeadingError;
        // MS-TDS 2.2.7.10 and 2.2.7.6: ERROR and DONE_MORE | DONE_ERROR.
        let tokens = build_leading_error_tokens(&LeadingError::new(1222, 16, "lock \u{1f4a1}"));
        assert_eq!(
            tokens.as_ref(),
            [
                0xaa, 0x1c, 0x00, 0xc6, 0x04, 0x00, 0x00, 0x01, 0x10, 0x07, 0x00, b'l', 0x00, b'o',
                0x00, b'c', 0x00, b'k', 0x00, b' ', 0x00, 0x3d, 0xd8, 0xa1, 0xdc, 0x00, 0x00, 0x01,
                0x00, 0x00, 0x00, 0xfd, 0x03, 0x00, 0xc1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00,
            ]
        );
    }

    #[test]
    fn test_build_query_result_prepends_leading_error() {
        use crate::query_response::{
            ColumnDefinition, ColumnValue, LeadingError, QueryResponse, Row, SqlDataType,
        };
        let response = QueryResponse::new(
            vec![ColumnDefinition::new("id", SqlDataType::Int)],
            vec![Row::new(vec![ColumnValue::Int(10)])],
        )
        .with_leading_error(LeadingError::new(1222, 16, "lock timeout"));

        let with_error = build_query_result(&response);
        // First token after the packet header is the ERROR token, not ColMetadata.
        assert_eq!(with_error[PACKET_HEADER_SIZE], TokenType::Error as u8);

        // Without a leading error the same response starts with ColMetadata.
        let mut plain = response.clone();
        plain.leading_error = None;
        let without_error = build_query_result(&plain);
        assert_eq!(
            without_error[PACKET_HEADER_SIZE],
            TokenType::ColMetadata as u8
        );
    }

    #[test]
    fn test_build_query_results_appends_following_terminal_error_with_info() {
        use crate::query_response::{InfoMessage, QueryResponse, ResultSetResponse, TerminalError};

        let first = QueryResponse::select_one();
        let failing = QueryResponse::error_only(TerminalError::new(50000, 16, "boom"))
            .with_info_tokens(vec![InfoMessage::new(50001, 10, "note")]);
        let packet = build_query_results(
            &first,
            &[],
            &[ResultSetResponse::new(failing, Vec::new())],
            &[],
        );

        let payload = &packet[PACKET_HEADER_SIZE..];
        let mut expected_tail = BytesMut::new();
        expected_tail.extend_from_slice(&build_info_token(&InfoMessage::new(50001, 10, "note")));
        expected_tail.extend_from_slice(&build_terminal_error_tokens(&TerminalError::new(
            50000, 16, "boom",
        )));
        assert_eq!(payload[0], TokenType::ColMetadata as u8);
        assert!(payload.ends_with(&expected_tail));
        let first_done_start = payload.len() - expected_tail.len() - 13;
        assert_eq!(payload[first_done_start], TokenType::Done as u8);
        assert_eq!(
            u16::from_le_bytes([payload[first_done_start + 1], payload[first_done_start + 2]]),
            DONE_MORE
        );
    }

    /// A terminal error ends the response wherever it is: the sets after it
    /// are not sent, and it takes the trailing INFO and the flags of the last
    /// set's DONE, in a batch and in a procedure. It also takes precedence
    /// over its set's leading error.
    #[test]
    fn a_terminal_error_ends_the_response_where_it_is() {
        use crate::query_response::{
            InfoMessage, LeadingError, QueryResponse, ResultSetResponse, TerminalError,
        };

        let empty = QueryResponse::new(Vec::new(), Vec::new());
        let failing = |number| {
            QueryResponse::error_only(TerminalError::new(number, 16, "boom"))
                .with_info_tokens(vec![InfoMessage::new(50001, 10, "note")])
        };
        let trailing = [InfoMessage::new(50002, 10, "after")];
        // TokenType, Status, CurCmd and DoneRowCount (MS-TDS 2.2.7.6-2.2.7.8).
        let done = |token: TokenType, status: u16, cur_cmd: u16| {
            let mut bytes = vec![token as u8];
            bytes.extend(status.to_le_bytes());
            bytes.extend(cur_cmd.to_le_bytes());
            bytes.extend([0; 8]);
            bytes
        };
        // COLMETADATA of no columns (MS-TDS 2.2.7.4), closed with DONE_MORE.
        let empty_set = |token| {
            let mut bytes = vec![TokenType::ColMetadata as u8, 0, 0];
            bytes.extend(done(token, DONE_MORE, 0xC1));
            bytes
        };
        let mut error = build_info_token(&InfoMessage::new(50001, 10, "note")).to_vec();
        error.extend_from_slice(&build_error_token(50000, 16, "boom"));
        error.extend_from_slice(&build_info_token(&trailing[0]));
        // RETURNSTATUS 0 (MS-TDS 2.2.7.18) and DONEPROC carrying DONE_ERROR (2.2.7.8).
        let mut procedure_end = vec![TokenType::ReturnStatus as u8, 0, 0, 0, 0];
        procedure_end.extend(done(TokenType::DoneProc, DONE_ERROR, 0xE0));

        for (case, sets, sent_before) in [
            ("first", [failing(50000), empty.clone(), empty.clone()], 0),
            (
                "first, over a leading error",
                [
                    failing(50000).with_leading_error(LeadingError::new(50004, 16, "lead")),
                    empty.clone(),
                    empty.clone(),
                ],
                0,
            ),
            ("middle", [empty.clone(), failing(50000), empty.clone()], 1),
            ("last", [empty.clone(), empty.clone(), failing(50000)], 2),
            (
                "first of two",
                [empty.clone(), failing(50000), failing(50003)],
                1,
            ),
        ] {
            let following: Vec<_> = sets[1..]
                .iter()
                .map(|set| ResultSetResponse::new(set.clone(), Vec::new()))
                .collect();
            let mut batch = empty_set(TokenType::Done).repeat(sent_before);
            batch.extend_from_slice(&error);
            batch.extend(done(TokenType::Done, DONE_ERROR, 0xC1));
            assert_eq!(
                &build_query_results(&sets[0], &[], &following, &trailing)[PACKET_HEADER_SIZE..],
                batch.as_slice(),
                "batch, {case}"
            );

            // Every set in a procedure closes with DONEINPROC before RETURNSTATUS and DONEPROC.
            let mut procedure = empty_set(TokenType::DoneInProc).repeat(sent_before);
            procedure.extend_from_slice(&error);
            procedure.extend(done(TokenType::DoneInProc, DONE_ERROR | DONE_MORE, 0xC1));
            procedure.extend_from_slice(&procedure_end);
            assert_eq!(
                &build_procedure_results(&sets[0], &[], &following, &trailing, None)
                    [PACKET_HEADER_SIZE..],
                procedure.as_slice(),
                "procedure, {case}"
            );
        }
    }

    /// Builds the ALL_HEADERS bytes a real client sends: a total-length DWORD
    /// followed by a single TransactionDescriptor header
    /// (length=18, type=0x0002, transaction_descriptor, outstanding_request_count).
    fn all_headers_with_transaction_descriptor(
        transaction_descriptor: u64,
        outstanding_request_count: u32,
    ) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&22u32.to_le_bytes()); // ALL_HEADERS total length
        data.extend_from_slice(&18u32.to_le_bytes()); // this header's length
        data.extend_from_slice(&HEADER_TYPE_TRANSACTION_DESCRIPTOR.to_le_bytes());
        data.extend_from_slice(&transaction_descriptor.to_le_bytes());
        data.extend_from_slice(&outstanding_request_count.to_le_bytes());
        data
    }

    #[test]
    fn test_parse_transaction_descriptor_header_extracts_autocommit_values() {
        let data = all_headers_with_transaction_descriptor(0, 1);
        assert_eq!(parse_transaction_descriptor_header(&data), Some((0, 1)));
    }

    #[test]
    fn test_parse_transaction_descriptor_header_extracts_in_transaction_values() {
        let data = all_headers_with_transaction_descriptor(42, 3);
        assert_eq!(parse_transaction_descriptor_header(&data), Some((42, 3)));
    }

    #[test]
    fn test_parse_transaction_descriptor_header_none_without_all_headers() {
        assert_eq!(parse_transaction_descriptor_header(&[]), None);
        assert_eq!(parse_transaction_descriptor_header(&[1, 2, 3]), None);
    }

    #[test]
    fn test_parse_transaction_descriptor_header_none_when_length_exceeds_data() {
        // Claims a 100-byte ALL_HEADERS block but supplies far fewer bytes.
        let mut data = Vec::new();
        data.extend_from_slice(&100u32.to_le_bytes());
        assert_eq!(parse_transaction_descriptor_header(&data), None);
    }

    #[test]
    fn prepend_reset_ack_leaves_malformed_trailing_bytes_unchanged() {
        let mut trailing = frame_message(PacketType::TabularResult, build_done_token(0));
        trailing.extend_from_slice(&[0x04, 0x01, 0x00]);
        assert_eq!(prepend_reset_connection_ack(trailing.clone()), trailing);
    }

    #[test]
    fn check_request_body_reports_header_batch_and_tm_breaches() {
        let valid_batch = {
            let mut body = all_headers_with_transaction_descriptor(0, 1);
            body.extend("SELECT 1".encode_utf16().flat_map(u16::to_le_bytes));
            body
        };
        let ok = check_request_body(PacketType::SqlBatch, &valid_batch, 0x7400_0004);
        assert!(ok.breaches.is_empty());
        assert!(ok.rejection.is_none());

        // Odd SQLText byte count (MS-TDS 2.2.6.7).
        let mut odd_batch = valid_batch.clone();
        odd_batch.push(0xFF);
        let odd = check_request_body(PacketType::SqlBatch, &odd_batch, 0x7400_0004);
        assert!(odd.breaches.iter().any(|b| b.contains("MS-TDS 2.2.6.7")));

        // Undefined TransactionManager RequestType (MS-TDS 2.2.6.9).
        let mut bad_tm = all_headers_with_transaction_descriptor(0, 1);
        bad_tm.extend_from_slice(&2u16.to_le_bytes());
        let tm = check_request_body(PacketType::TransactionManager, &bad_tm, 0x7400_0004);
        assert!(tm.breaches.iter().any(|b| b.contains("RequestType 2")));

        // Trace Activity header below TDS 7.4 MUST be rejected (MS-TDS 2.2.5.3.3).
        let mut with_trace = Vec::new();
        let total = 4 + 18 + 26u32;
        with_trace.extend_from_slice(&total.to_le_bytes());
        with_trace.extend_from_slice(&18u32.to_le_bytes());
        with_trace.extend_from_slice(&HEADER_TYPE_TRANSACTION_DESCRIPTOR.to_le_bytes());
        with_trace.extend_from_slice(&[0u8; 12]);
        with_trace.extend_from_slice(&26u32.to_le_bytes());
        with_trace.extend_from_slice(&HEADER_TYPE_TRACE_ACTIVITY.to_le_bytes());
        with_trace.extend_from_slice(&[0u8; 20]);
        let trace_73 = check_request_body(PacketType::SqlBatch, &with_trace, 0x730B_0003);
        assert_eq!(trace_73.rejection, Some(TRACE_ACTIVITY_REJECTION));
        assert!(
            trace_73
                .breaches
                .iter()
                .any(|b| b.contains("MS-TDS 2.2.5.3.3"))
        );
        let trace_74 = check_request_body(PacketType::SqlBatch, &with_trace, 0x7400_0004);
        assert!(trace_74.breaches.is_empty());
        assert!(trace_74.rejection.is_none());

        // Query Notifications header with odd NotifyId and extra trailing bytes (MS-TDS 2.2.5.3.1).
        let mut bad_qn = Vec::new();
        let qn_data: &[u8] = &[1, 0, b'x', 0, 0, 0xAA, 0xBB];
        let qn_len = (6 + qn_data.len()) as u32;
        bad_qn.extend_from_slice(&(4 + 18 + qn_len).to_le_bytes());
        bad_qn.extend_from_slice(&18u32.to_le_bytes());
        bad_qn.extend_from_slice(&HEADER_TYPE_TRANSACTION_DESCRIPTOR.to_le_bytes());
        bad_qn.extend_from_slice(&[0u8; 12]);
        bad_qn.extend_from_slice(&qn_len.to_le_bytes());
        bad_qn.extend_from_slice(&HEADER_TYPE_QUERY_NOTIFICATIONS.to_le_bytes());
        bad_qn.extend_from_slice(qn_data);
        let qn = check_request_body(PacketType::SqlBatch, &bad_qn, 0x7400_0004);
        assert!(qn.breaches.iter().any(|b| b.contains("NotifyId")));
        assert!(qn.breaches.iter().any(|b| b.contains("NotifyTimeout")));
    }

    #[test]
    fn fixed_width_tlv_parsers_reject_wrong_length_and_truncated_entries() {
        // Login7 FeatureExt with Data Classification declaring 2 bytes (1 present)
        // or 2 bytes (2 present): MS-TDS 2.2.6.4 fixes the version payload at 1 byte.
        for (feat_len, data_bytes) in [(2u32, &[2u8][..]), (2u32, &[2u8, 0][..])] {
            let mut payload = BytesMut::zeroed(64);
            payload[27] = 0x10;
            payload[56] = 60;
            payload[60..64].copy_from_slice(&64u32.to_le_bytes());
            payload.put_u8(FEATURE_EXT_DATA_CLASSIFICATION);
            payload.put_u32_le(feat_len);
            payload.put_slice(data_bytes);
            assert_eq!(
                parse_login7_auth(&payload).data_classification_version,
                None,
                "feat_len={feat_len}, data={data_bytes:?}"
            );
        }

        // Login7 SessionRecovery whose declared FeatureDataLen runs past the packet.
        let mut truncated_recovery = BytesMut::zeroed(64);
        truncated_recovery[27] = 0x10;
        truncated_recovery[56] = 60;
        truncated_recovery[60..64].copy_from_slice(&64u32.to_le_bytes());
        truncated_recovery.put_u8(FEATURE_EXT_SESSION_RECOVERY);
        truncated_recovery.put_u32_le(100);
        truncated_recovery.put_slice(&[1, 2, 3]);
        assert_eq!(
            parse_login7(&truncated_recovery).1,
            SessionRecoveryRequest::default()
        );

        // TransactionDescriptor header whose HeaderLength is 20 instead of 18 (MS-TDS 2.2.5.3.2).
        let mut wide_td = Vec::new();
        wide_td.extend_from_slice(&24u32.to_le_bytes());
        wide_td.extend_from_slice(&20u32.to_le_bytes());
        wide_td.extend_from_slice(&HEADER_TYPE_TRANSACTION_DESCRIPTOR.to_le_bytes());
        wide_td.extend_from_slice(&0u64.to_le_bytes());
        wide_td.extend_from_slice(&1u32.to_le_bytes());
        wide_td.extend_from_slice(&[0, 0]);
        assert_eq!(parse_transaction_descriptor_header(&wide_td), None);

        // TransactionManager request with TotalLength < 4 (MS-TDS 2.2.5.3).
        for bad_total in [0u32, 3] {
            let mut body = bad_total.to_le_bytes().to_vec();
            body.extend_from_slice(&TM_BEGIN_XACT.to_le_bytes());
            assert_eq!(
                parse_transaction_manager_request(&body),
                None,
                "total={bad_total}"
            );
        }
    }

    #[test]
    fn varchar_envchange_enforces_b_varchar_255_utf16_unit_limit() {
        let bmp_255 = "a".repeat(255);
        let bmp_256 = "a".repeat(256);
        let supp_255 = format!("{}a", "\u{1F4A1}".repeat(127));
        let supp_256 = "\u{1F4A1}".repeat(128);
        assert_eq!(supp_255.encode_utf16().count(), 255);
        assert_eq!(supp_256.chars().count(), 128);
        assert_eq!(supp_256.encode_utf16().count(), 256);

        for (case, value) in [
            ("255 BMP", &bmp_255),
            ("255 UTF-16 with surrogates", &supp_255),
        ] {
            for (env_type, token) in [
                (1u8, build_database_envchange_token(value)),
                (2u8, build_language_envchange_token(value)),
            ] {
                assert_eq!(token[0], TokenType::EnvChange as u8, "{case}");
                assert_eq!(u16::from_le_bytes([token[1], token[2]]), 513, "{case}");
                assert_eq!(token[3], env_type, "{case}");
                assert_eq!(token[4], 255, "{case}");
                assert_eq!(token.len(), 3 + 513, "{case}");
                assert_eq!(*token.last().unwrap(), 0, "{case}");
            }
        }

        for (case, value) in [
            ("256 BMP", &bmp_256),
            ("128 supplementary (256 units)", &supp_256),
        ] {
            assert!(
                std::panic::catch_unwind(|| build_database_envchange_token(value)).is_err(),
                "database token accepted {case}"
            );
            assert!(
                std::panic::catch_unwind(|| build_language_envchange_token(value)).is_err(),
                "language token accepted {case}"
            );
        }
    }

    #[test]
    fn length_prefixed_token_builders_reject_truncating_overflow() {
        use crate::query_response::{ColumnDefinition, InfoMessage, QueryResponse, SqlDataType};

        let bmp_255 = "a".repeat(255);
        let bmp_256 = "a".repeat(256);
        let supp_256 = "\u{1F4A1}".repeat(128);
        let u16_overflow = "a".repeat(32_765);

        // INFO: 255-unit server/proc names succeed; 256 units (BMP or supplementary) and
        // u16 token-body overflow are rejected.
        let mut max_info = InfoMessage::new(1, 10, "ok");
        max_info.server_name = bmp_255.clone();
        max_info.proc_name = bmp_255.clone();
        let encoded_info = build_info_token(&max_info);
        assert_eq!(encoded_info[0], TokenType::Info as u8);

        for (case, mut bad) in [
            ("INFO server_name 256 BMP", InfoMessage::new(1, 10, "ok")),
            (
                "INFO server_name 256 surrogate units",
                InfoMessage::new(1, 10, "ok"),
            ),
            ("INFO proc_name 256 BMP", InfoMessage::new(1, 10, "ok")),
            (
                "INFO message u16 token overflow",
                InfoMessage::new(1, 10, u16_overflow.clone()),
            ),
        ] {
            if case.contains("server_name 256 BMP") {
                bad.server_name = bmp_256.clone();
            } else if case.contains("server_name 256 surrogate") {
                bad.server_name = supp_256.clone();
            } else if case.contains("proc_name") {
                bad.proc_name = bmp_256.clone();
            }
            assert!(
                std::panic::catch_unwind(|| build_info_token(&bad)).is_err(),
                "{case} must be rejected"
            );
        }

        // ERROR token u16 body length overflow.
        let ok_err = build_error_token(50000, 16, &"a".repeat(32_760));
        assert_eq!(u16::from_le_bytes([ok_err[1], ok_err[2]]), 65_534);
        assert!(
            std::panic::catch_unwind(|| build_error_token(50000, 16, &"a".repeat(32_761))).is_err(),
            "ERROR u16 token overflow must be rejected"
        );

        // ColMetadata column name B_VARCHAR overflow (BMP and supplementary).
        let ok_col = QueryResponse::new(
            vec![ColumnDefinition::new(bmp_255, SqlDataType::Int)],
            Vec::new(),
        );
        assert!(!build_query_result(&ok_col).is_empty());
        for (case, name) in [
            ("ColMetadata 256 BMP", bmp_256.clone()),
            ("ColMetadata 128 supplementary", supp_256.clone()),
        ] {
            let bad = QueryResponse::new(
                vec![ColumnDefinition::new(name, SqlDataType::Int)],
                Vec::new(),
            );
            assert!(
                std::panic::catch_unwind(|| build_query_result(&bad)).is_err(),
                "{case} must be rejected"
            );
        }

        // RETURNVALUE parameter name B_VARCHAR overflow.
        assert!(
            std::panic::catch_unwind(|| put_b_varchar(
                &mut BytesMut::new(),
                &bmp_256,
                "RETURNVALUE parameter name"
            ))
            .is_err(),
            "RETURNVALUE 256-unit name must be rejected"
        );

        // Routing and Enhanced Routing ENVCHANGE u16 token-body overflow.
        assert!(
            std::panic::catch_unwind(|| build_routing_envchange_token(&u16_overflow, 1433))
                .is_err(),
            "Routing ENVCHANGE u16 overflow must be rejected"
        );
        assert!(
            std::panic::catch_unwind(|| {
                build_enhanced_routing_envchange_token(&u16_overflow, 1433, "db")
            })
            .is_err(),
            "Enhanced Routing ENVCHANGE u16 overflow must be rejected"
        );
    }

    /// Inside a procedure (`MS-TDS 2.2.7.7`), a statement-scoped leading error
    /// closes with `DONEINPROC` (`0xFF`, `DONE_MORE | DONE_ERROR`), not `DONE`
    /// (`0xFD`), matching the row set's own `DONEINPROC` before `RETURNSTATUS`
    /// and `DONEPROC`. A SQL batch still closes the leading error with `DONE`.
    #[test]
    fn procedure_results_use_doneinproc_for_leading_error() {
        use crate::query_response::{LeadingError, QueryResponse};

        let response =
            QueryResponse::select_one().with_leading_error(LeadingError::new(1222, 16, "lock"));
        let error_bytes = build_error_token(1222, 16, "lock");

        // Procedure: ERROR + DONEINPROC(MORE|ERROR) + COLMETADATA + ROW +
        // DONEINPROC(MORE, 1) + RETURNSTATUS(0) + RETURNVALUE(@handle=7) + DONEPROC(0).
        let proc_wire = build_procedure_results(&response, &[], &[], &[], Some(7));
        let proc_payload = test_oracle::message_payload(&proc_wire);
        assert!(proc_payload.starts_with(&error_bytes));
        let after_error = &proc_payload[error_bytes.len()..];
        assert_eq!(
            &after_error[..13],
            &[0xFF, 0x03, 0x00, 0xC1, 0x00, 0, 0, 0, 0, 0, 0, 0, 0],
            "leading error inside procedure must close with DONEINPROC"
        );
        // Followed by ColMetadata (0x81), Row (0xD1), DONEINPROC (0xFF, MORE, 1 row).
        assert_eq!(after_error[13], 0x81);
        let row_done_start = 13 + 12 + 6;
        assert_eq!(
            &after_error[row_done_start..row_done_start + 13],
            &[0xFF, 0x01, 0x00, 0xC1, 0x00, 1, 0, 0, 0, 0, 0, 0, 0],
        );
        let proc_tail = &after_error[row_done_start + 13..];
        assert_eq!(&proc_tail[..5], &[0x79, 0, 0, 0, 0]); // RETURNSTATUS 0
        assert_eq!(proc_tail[5], 0xAC); // RETURNVALUE @handle
        assert_eq!(
            &proc_tail[proc_tail.len() - 13..],
            &[0xFE, 0x00, 0x00, 0xE0, 0x00, 0, 0, 0, 0, 0, 0, 0, 0], // DONEPROC
        );

        // SQL batch: leading error still closes with DONE (0xFD, MORE|ERROR).
        let batch_wire = build_query_results(&response, &[], &[], &[]);
        let batch_payload = test_oracle::message_payload(&batch_wire);
        assert!(batch_payload.starts_with(&error_bytes));
        assert_eq!(
            &batch_payload[error_bytes.len()..error_bytes.len() + 13],
            &[0xFD, 0x03, 0x00, 0xC1, 0x00, 0, 0, 0, 0, 0, 0, 0, 0],
            "leading error in SQL batch must close with DONE"
        );
    }

    #[test]
    fn packet_type_try_from_recognizes_bulk_load_and_rejects_unknown() {
        assert_eq!(PacketType::try_from(0x07).unwrap(), PacketType::BulkLoad);
        assert_eq!(PacketType::BulkLoad as u8, 0x07);
        for invalid in [0x00u8, 0x02, 0x05, 0x09, 0xFF] {
            assert!(matches!(
                PacketType::try_from(invalid),
                Err(ProtocolError::InvalidPacketType(b)) if b == invalid
            ));
        }
    }
}
