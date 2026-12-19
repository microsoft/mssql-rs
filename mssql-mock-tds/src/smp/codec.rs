// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `[MC-SMP]` frame codec, mock configuration, and telemetry records.

use byteorder::{ByteOrder, LittleEndian};

use crate::prepared::RpcProcCall;
use crate::protocol::ProtocolError;

/// `MC-SMP 2.2.1`: SMP magic byte (`SMID`).
pub const SMP_ID: u8 = 0x53;

/// `MC-SMP 2.2`: SMP header size in bytes.
pub const SMP_HEADER_SIZE: usize = 16;

/// `MC-SMP 3.1.3.1`: initial window size.
pub const INITIAL_SMP_WINDOW: u32 = 4;

/// `MC-SMP 2.2.1.1`: mutually exclusive SMP control flags.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmpFlags {
    Syn = 0x01,
    Ack = 0x02,
    Fin = 0x04,
    Data = 0x08,
}

impl SmpFlags {
    pub fn from_byte(b: u8) -> Result<Self, ProtocolError> {
        match b {
            0x01 => Ok(Self::Syn),
            0x02 => Ok(Self::Ack),
            0x04 => Ok(Self::Fin),
            0x08 => Ok(Self::Data),
            other => Err(ProtocolError::Protocol(format!(
                "Invalid SMP control flags: 0x{other:02x}"
            ))),
        }
    }
}

/// 16-byte little-endian SMP header (`MC-SMP 2.2.1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmpHeader {
    pub flags: SmpFlags,
    pub sid: u16,
    pub length: u32,
    pub seqnum: u32,
    pub wndw: u32,
}

impl SmpHeader {
    pub fn syn(sid: u16, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Syn,
            sid,
            length: SMP_HEADER_SIZE as u32,
            seqnum: 0,
            wndw,
        }
    }

    pub fn ack(sid: u16, seqnum: u32, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Ack,
            sid,
            length: SMP_HEADER_SIZE as u32,
            seqnum,
            wndw,
        }
    }

    pub fn fin(sid: u16, seqnum: u32, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Fin,
            sid,
            length: SMP_HEADER_SIZE as u32,
            seqnum,
            wndw,
        }
    }

    pub fn data(sid: u16, payload_len: usize, seqnum: u32, wndw: u32) -> Self {
        let length = SMP_HEADER_SIZE
            .checked_add(payload_len)
            .and_then(|total| u32::try_from(total).ok())
            .expect("SMP DATA packet length overflows u32");
        Self {
            flags: SmpFlags::Data,
            sid,
            length,
            seqnum,
            wndw,
        }
    }

    pub fn payload_len(&self) -> usize {
        (self.length as usize).saturating_sub(SMP_HEADER_SIZE)
    }

    pub fn encode(&self, out: &mut [u8; SMP_HEADER_SIZE]) {
        out[0] = SMP_ID;
        out[1] = self.flags as u8;
        LittleEndian::write_u16(&mut out[2..4], self.sid);
        LittleEndian::write_u32(&mut out[4..8], self.length);
        LittleEndian::write_u32(&mut out[8..12], self.seqnum);
        LittleEndian::write_u32(&mut out[12..16], self.wndw);
    }

    pub fn decode(bytes: &[u8; SMP_HEADER_SIZE]) -> Result<Self, ProtocolError> {
        if bytes[0] != SMP_ID {
            return Err(ProtocolError::Protocol(format!(
                "Invalid SMP SMID: 0x{:02x}",
                bytes[0]
            )));
        }
        let flags = SmpFlags::from_byte(bytes[1])?;
        let sid = LittleEndian::read_u16(&bytes[2..4]);
        let length = LittleEndian::read_u32(&bytes[4..8]);
        let seqnum = LittleEndian::read_u32(&bytes[8..12]);
        let wndw = LittleEndian::read_u32(&bytes[12..16]);

        match flags {
            SmpFlags::Syn | SmpFlags::Ack | SmpFlags::Fin => {
                if length != SMP_HEADER_SIZE as u32 {
                    return Err(ProtocolError::Protocol(format!(
                        "Invalid SMP {flags:?} length: {length}"
                    )));
                }
            }
            SmpFlags::Data => {
                if length < SMP_HEADER_SIZE as u32 {
                    return Err(ProtocolError::Protocol(format!(
                        "Invalid SMP DATA length: {length}"
                    )));
                }
            }
        }
        Ok(Self {
            flags,
            sid,
            length,
            seqnum,
            wndw,
        })
    }
}

/// Configuration and fault-injection knobs for mock server MARS / SMP behavior.
#[derive(Debug, Clone)]
pub struct SmpMockConfig {
    /// Whether PRELOGIN echoes `MARS = 0x01` when client requests MARS.
    pub mars_supported: bool,
    /// Server major version advertised in PRELOGIN & LOGINACK (default 16 = SQL Server 2022).
    pub prelogin_major_version: u8,
    /// TDS version advertised in LOGINACK (default `0x74000004` = TDS 7.4).
    pub login_ack_tds_version: u32,
    /// When true, suppress `ENVCHANGE` type 18 on `RESETCONNECTION` to test fail-closed verification.
    pub omit_reset_connection_ack: bool,
    /// Optional outbound chunk size for splitting TDS responses, as the other
    /// output options shape them, across multiple SMP DATA frames.
    pub split_smp_data_chunk_size: Option<usize>,
    /// When true, emit a 0-byte SMP DATA frame (`LENGTH = 16`) before each response.
    pub emit_zero_byte_data_before_response: bool,
    /// Optional SID on which the server withholds receive-window credit, in ACKs
    /// and in the WNDW of its DATA frames (tests client send-window stall/cancel).
    pub stall_ack_on_sid: Option<u16>,
    /// Ends the `stall_ack_on_sid` stall this long after the first `DATA` frame
    /// it receives on that SID, sending the withheld ACKs, except on a session
    /// it has closed with `FIN`, and acknowledging normally afterwards.
    pub stall_ack_release_after: Option<std::time::Duration>,
    /// Optional SID on which the server closes the session with `FIN`
    /// (MC-SMP 3.1.4.4) after a response, once the session owes nothing else: a
    /// held last packet, or an ATTENTION's acknowledgment still in flight, goes
    /// out first.
    pub server_fin_after_response_on_sid: Option<u16>,
    /// Ends every response with a payload-free end-of-message packet, the final
    /// DONE arriving in a packet without EOM, as a server whose last token fills
    /// a packet can send it.
    pub empty_eom_after_response: bool,
    /// Holds the payload-free end-of-message packet of
    /// `empty_eom_after_response` this long after its response, as a server that
    /// still owes a response's last packet; its request counts as pending
    /// meanwhile, so a COMMIT or ROLLBACK from another session fails with 3981.
    pub empty_eom_delay: Option<std::time::Duration>,
}

impl Default for SmpMockConfig {
    fn default() -> Self {
        Self {
            mars_supported: true,
            prelogin_major_version: 16,
            login_ack_tds_version: 0x74000004,
            omit_reset_connection_ack: false,
            split_smp_data_chunk_size: None,
            emit_zero_byte_data_before_response: false,
            stall_ack_on_sid: None,
            stall_ack_release_after: None,
            server_fin_after_response_on_sid: None,
            empty_eom_after_response: false,
            empty_eom_delay: None,
        }
    }
}

/// Telemetry recorded by the mock server for MARS / SMP verification.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmpConnectionDetails {
    /// True if client requested MARS in PRELOGIN and server accepted it.
    pub mars_negotiated: bool,
    /// Total SMP `SYN` packets accepted on this connection.
    pub smp_syn_count: u64,
    /// Total SMP `FIN` packets received from the client on this connection.
    pub smp_fin_count: u64,
    /// SIDs the client sent `FIN` on, in arrival order.
    pub fin_sids: Vec<u16>,
    /// SIDs the client sent `FIN` on while a request there was still active: a
    /// partial message, a response being produced, or output not yet sent. SQL
    /// Server 2025 puts the server session in the kill state then, and the
    /// connection's next request fails with Msg 596; MC-SMP 3.1.4.4 lets a
    /// client close a session at any time without saying what happens to its
    /// running request.
    pub fins_on_active_requests: Vec<u16>,
    /// SIDs opened on this connection, in arrival order.
    pub opened_sids: Vec<u16>,
    /// Count of requests carrying `RESETCONNECTION` or `RESETCONNECTIONSKIPTRAN`.
    pub reset_connection_count: u64,
    /// Every TDS packet received, across all SIDs, in arrival order.
    pub tds_packets: Vec<SmpTdsPacketRecord>,
    /// `(SID, WNDW)` advertised by each client `SYN`, in arrival order.
    pub syn_windows: Vec<(u16, u32)>,
    /// `(SID, SEQNUM, WNDW)` of each client `ACK`, in arrival order.
    pub client_acks: Vec<(u16, u32, u32)>,
    /// Client protocol violations. The mock closes the connection on each but
    /// these, which it records and tolerates as a server may: a request sent on
    /// a session before the response to its previous request ended, which it
    /// queues (MS-TDS 3.3.5.9); from TDS 7.3 on, a request packet that does not
    /// end its message but is shorter than the packet size (MS-TDS 2.2.3.1.3),
    /// once per message; a packet whose Status sets IGNORE without EOM, sets
    /// both reset bits, or sets a reset bit outside the first packet of a batch,
    /// RPC or transaction manager request (MS-TDS 2.2.3.1.2); an ATTENTION that
    /// carries data (MS-TDS 2.2.3.1.1); a batch or transaction manager request
    /// whose ALL_HEADERS breaks MS-TDS 2.2.5.3 to 2.2.5.3.3, a batch whose
    /// SQLText has an odd byte count (MS-TDS 2.2.6.7), and a transaction
    /// manager request whose RequestType is missing or undefined (MS-TDS
    /// 2.2.6.9), where a batch, RPC, or transaction manager request with a
    /// Trace Activity header below TDS 7.4 is also rejected with an error, as
    /// MS-TDS 2.2.5.3.3 requires (an RPC request with other ALL_HEADERS
    /// breaches or malformed target/parameters, a BulkLoad request with a
    /// malformed token stream, or a transaction manager request with a
    /// malformed payload closes the connection); a SYN whose SEQNUM is not 0
    /// (MC-SMP 2.2.2, 3.2.4.1); and a FIN whose SEQNUM is not the last DATA's
    /// (MC-SMP 2.2.1, 3.1.5.1.3).
    pub protocol_violations: Vec<String>,
    /// `(SID, call)` of each RPC request calling a system stored procedure (by
    /// `ProcID` or normalized name), in arrival order (MS-TDS 2.2.6.6), such as
    /// `sp_prepexec`, `sp_execute` or `sp_unprepare` and the handle it names.
    pub rpc_calls: Vec<(u16, RpcProcCall)>,
    /// Request types (`MS-TDS 2.2.6.9`) of the transaction manager requests that
    /// arrived while a request on another session was still pending (running or
    /// owing output), in arrival order. SQL Server 2025 refuses COMMIT and
    /// ROLLBACK then with error 3981, which the MARS transaction descriptor rules
    /// (MS-TDS 2.2.5.3.2) leave unstated; this records every type, including
    /// those the mock answers normally.
    pub tm_requests_beside_pending: Vec<u16>,
}

/// One TDS packet the mock received inside an SMP `DATA` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmpTdsPacketRecord {
    pub sid: u16,
    pub packet_type: u8,
    /// Raw status byte (`MS-TDS 2.2.3.1.2`): EOM `0x01`, IGNORE `0x02`,
    /// RESETCONNECTION `0x08`, RESETCONNECTIONSKIPTRAN `0x10`.
    pub status: u8,
    pub length: u16,
    /// `(TransactionDescriptor, OutstandingRequestCount)` from the ALL_HEADERS of
    /// the first packet of a SQL batch, RPC, or transaction manager request.
    pub transaction_descriptor: Option<(u64, u32)>,
}

#[inline]
pub(super) fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
pub(super) fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

#[inline]
pub(super) fn seq_ge(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) >= 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared::SP_PREPEXEC;

    /// Independent little-endian wire vectors from `MC-SMP 2.2.1` for SYN, ACK,
    /// FIN, non-empty DATA, and 0-byte DATA frames.
    #[test]
    fn encodes_and_decodes_fixed_byte_headers_for_all_packet_types() {
        let cases: [(&str, SmpHeader, [u8; SMP_HEADER_SIZE], usize); 5] = [
            (
                "SYN",
                SmpHeader::syn(0x0102, 0x0304_0506),
                [
                    0x53, 0x01, 0x02, 0x01, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06,
                    0x05, 0x04, 0x03,
                ],
                0,
            ),
            (
                "ACK",
                SmpHeader::ack(0x1234, 0x0102_0304, 0x0506_0708),
                [
                    0x53, 0x02, 0x34, 0x12, 0x10, 0x00, 0x00, 0x00, 0x04, 0x03, 0x02, 0x01, 0x08,
                    0x07, 0x06, 0x05,
                ],
                0,
            ),
            (
                "FIN",
                SmpHeader::fin(0xABCD, 0x1122_3344, 0x5566_7788),
                [
                    0x53, 0x04, 0xCD, 0xAB, 0x10, 0x00, 0x00, 0x00, 0x44, 0x33, 0x22, 0x11, 0x88,
                    0x77, 0x66, 0x55,
                ],
                0,
            ),
            (
                "DATA (256-byte payload)",
                SmpHeader::data(0x0007, 0x0100, 0x0000_0001, 0x0000_0005),
                [
                    0x53, 0x08, 0x07, 0x00, 0x10, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x05,
                    0x00, 0x00, 0x00,
                ],
                0x0100,
            ),
            (
                "DATA (0-byte payload)",
                SmpHeader::data(0x0003, 0, 0x0000_0002, 0x0000_0006),
                [
                    0x53, 0x08, 0x03, 0x00, 0x10, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x06,
                    0x00, 0x00, 0x00,
                ],
                0,
            ),
        ];

        for (label, header, expected_bytes, expected_payload_len) in cases {
            let mut encoded = [0xFFu8; SMP_HEADER_SIZE];
            header.encode(&mut encoded);
            assert_eq!(encoded, expected_bytes, "{label}: encode");

            let decoded = SmpHeader::decode(&expected_bytes).unwrap();
            assert_eq!(decoded, header, "{label}: decode");
            assert_eq!(
                decoded.payload_len(),
                expected_payload_len,
                "{label}: payload_len"
            );
        }
    }

    /// `MC-SMP 2.2.1.1`: only the four mutually exclusive flag bits (`0x01`,
    /// `0x02`, `0x04`, `0x08`) are valid; every other byte value is rejected.
    #[test]
    fn flags_from_byte_accepts_only_single_valid_bits() {
        for byte in 0u8..=u8::MAX {
            match byte {
                0x01 => assert_eq!(SmpFlags::from_byte(byte).unwrap(), SmpFlags::Syn),
                0x02 => assert_eq!(SmpFlags::from_byte(byte).unwrap(), SmpFlags::Ack),
                0x04 => assert_eq!(SmpFlags::from_byte(byte).unwrap(), SmpFlags::Fin),
                0x08 => assert_eq!(SmpFlags::from_byte(byte).unwrap(), SmpFlags::Data),
                invalid => {
                    let err = SmpFlags::from_byte(invalid).unwrap_err();
                    match err {
                        ProtocolError::Protocol(msg) => assert!(
                            msg.contains(&format!("0x{invalid:02x}")),
                            "unexpected message for 0x{invalid:02x}: {msg}"
                        ),
                        other => panic!("expected ProtocolError::Protocol, got {other:?}"),
                    }
                }
            }
        }
    }

    /// `MC-SMP 2.2.1`: every `SMID` other than `0x53` is rejected even when
    /// the remaining 15 header bytes form a valid `SYN` header.
    #[test]
    fn decode_rejects_invalid_smid() {
        let mut valid_syn = [0u8; SMP_HEADER_SIZE];
        SmpHeader::syn(1, INITIAL_SMP_WINDOW).encode(&mut valid_syn);

        for smid in 0u8..=u8::MAX {
            if smid == SMP_ID {
                continue;
            }
            let mut raw = valid_syn;
            raw[0] = smid;
            let err = SmpHeader::decode(&raw).unwrap_err();
            match err {
                ProtocolError::Protocol(msg) => assert!(
                    msg.contains("SMID") && msg.contains(&format!("0x{smid:02x}")),
                    "unexpected SMID error for 0x{smid:02x}: {msg}"
                ),
                other => panic!("expected ProtocolError::Protocol, got {other:?}"),
            }
        }
    }

    /// `MC-SMP 2.2.1.1`: `SmpHeader::decode` rejects zero, combined, and
    /// reserved flag bits when `SMID` and `LENGTH` are otherwise valid.
    #[test]
    fn decode_rejects_invalid_flags() {
        let mut base = [0u8; SMP_HEADER_SIZE];
        SmpHeader::syn(1, INITIAL_SMP_WINDOW).encode(&mut base);

        for bad_flags in [0x00u8, 0x03, 0x05, 0x06, 0x09, 0x0F, 0x10, 0x80, 0xFF] {
            let mut raw = base;
            raw[1] = bad_flags;
            let err = SmpHeader::decode(&raw).unwrap_err();
            match err {
                ProtocolError::Protocol(msg) => assert!(
                    msg.contains("flags") && msg.contains(&format!("0x{bad_flags:02x}")),
                    "unexpected flags error for 0x{bad_flags:02x}: {msg}"
                ),
                other => panic!("expected ProtocolError::Protocol, got {other:?}"),
            }
        }
    }

    /// `MC-SMP 2.2.1`: `SYN`, `ACK`, and `FIN` require `LENGTH == 16`; `DATA`
    /// requires `LENGTH >= 16` (including 0-byte `DATA` at `LENGTH == 16`).
    #[test]
    fn decode_enforces_exact_length_for_control_packets_and_header_floor_for_data() {
        let build = |flag_byte: u8, length: u32| -> [u8; SMP_HEADER_SIZE] {
            let mut raw = [0u8; SMP_HEADER_SIZE];
            raw[0] = SMP_ID;
            raw[1] = flag_byte;
            LittleEndian::write_u16(&mut raw[2..4], 1);
            LittleEndian::write_u32(&mut raw[4..8], length);
            LittleEndian::write_u32(&mut raw[8..12], 0);
            LittleEndian::write_u32(&mut raw[12..16], INITIAL_SMP_WINDOW);
            raw
        };

        for (flag_byte, name) in [(0x01, "Syn"), (0x02, "Ack"), (0x04, "Fin")] {
            for bad_len in [0u32, 1, 15, 17, 32, u32::MAX] {
                let err = SmpHeader::decode(&build(flag_byte, bad_len)).unwrap_err();
                match err {
                    ProtocolError::Protocol(msg) => assert!(
                        msg.contains(name) && msg.contains(&bad_len.to_string()),
                        "{name} length {bad_len}: {msg}"
                    ),
                    other => panic!("expected ProtocolError::Protocol, got {other:?}"),
                }
            }
            let ok = SmpHeader::decode(&build(flag_byte, 16)).unwrap();
            assert_eq!(ok.length, 16);
            assert_eq!(ok.payload_len(), 0);
        }

        for bad_len in [0u32, 1, 15] {
            let err = SmpHeader::decode(&build(0x08, bad_len)).unwrap_err();
            match err {
                ProtocolError::Protocol(msg) => assert!(
                    msg.contains("DATA") && msg.contains(&bad_len.to_string()),
                    "DATA length {bad_len}: {msg}"
                ),
                other => panic!("expected ProtocolError::Protocol, got {other:?}"),
            }
        }

        for (valid_len, expected_payload) in [
            (16u32, 0usize),
            (17, 1),
            (16 + 4096, 4096),
            (u32::MAX, (u32::MAX as usize) - SMP_HEADER_SIZE),
        ] {
            let ok = SmpHeader::decode(&build(0x08, valid_len)).unwrap();
            assert_eq!(ok.flags, SmpFlags::Data);
            assert_eq!(ok.length, valid_len);
            assert_eq!(ok.payload_len(), expected_payload);
        }
    }

    /// `MC-SMP 2.2.2`, `3.2.4.1`: the codec decodes a `SYN` with non-zero
    /// `SEQNUM` intact so the upper SMP engine can record it as a tolerated
    /// violation rather than losing the field value.
    #[test]
    fn decode_preserves_nonzero_seqnum_on_syn_for_upper_layer_policy() {
        let raw = [
            SMP_ID, 0x01, 0x05, 0x00, 0x10, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x04, 0x00,
            0x00, 0x00,
        ];
        let decoded = SmpHeader::decode(&raw).unwrap();
        assert_eq!(
            decoded,
            SmpHeader {
                flags: SmpFlags::Syn,
                sid: 5,
                length: 16,
                seqnum: 7,
                wndw: INITIAL_SMP_WINDOW,
            }
        );
    }

    #[test]
    fn data_builder_accepts_zero_and_max_u32_length_and_payload_len_saturates() {
        let empty = SmpHeader::data(1, 0, 1, INITIAL_SMP_WINDOW);
        assert_eq!(empty.length, SMP_HEADER_SIZE as u32);
        assert_eq!(empty.payload_len(), 0);

        let max_payload = (u32::MAX as usize) - SMP_HEADER_SIZE;
        let max_frame = SmpHeader::data(1, max_payload, 2, INITIAL_SMP_WINDOW);
        assert_eq!(max_frame.length, u32::MAX);
        assert_eq!(max_frame.payload_len(), max_payload);

        let sub_header = SmpHeader {
            flags: SmpFlags::Data,
            sid: 1,
            length: 15,
            seqnum: 1,
            wndw: INITIAL_SMP_WINDOW,
        };
        assert_eq!(sub_header.payload_len(), 0);
    }

    #[test]
    #[should_panic(expected = "SMP DATA packet length overflows u32")]
    fn data_builder_panics_when_total_length_exceeds_u32_max() {
        let overflow_payload = ((u32::MAX as usize) - SMP_HEADER_SIZE) + 1;
        let _ = SmpHeader::data(1, overflow_payload, 1, INITIAL_SMP_WINDOW);
    }

    #[test]
    #[should_panic(expected = "SMP DATA packet length overflows u32")]
    fn data_builder_panics_on_usize_addition_overflow() {
        let _ = SmpHeader::data(1, usize::MAX, 1, INITIAL_SMP_WINDOW);
    }

    /// `MC-SMP 2.2.1`: 32-bit `SEQNUM` wraps from `0xFFFF_FFFF` to `0x0000_0000`.
    #[test]
    fn modular_sequence_comparisons_handle_ordering_and_wraparound() {
        let cases: [(u32, u32, bool, bool, bool); 19] = [
            // Equality across normal and boundary points.
            (0, 0, false, true, true),
            (1, 1, false, true, true),
            (0x7FFF_FFFF, 0x7FFF_FFFF, false, true, true),
            (0x8000_0000, 0x8000_0000, false, true, true),
            (u32::MAX, u32::MAX, false, true, true),
            // Ordinary ordering.
            (0, 1, true, true, false),
            (1, 0, false, false, true),
            (100, 200, true, true, false),
            (200, 100, false, false, true),
            // Wraparound across u32::MAX -> 0.
            (u32::MAX, 0, true, true, false),
            (0, u32::MAX, false, false, true),
            (u32::MAX - 3, 2, true, true, false),
            (2, u32::MAX - 3, false, false, true),
            // Half-space boundaries (+/-(2^31 - 1)) and antipodal 2^31.
            (0, 0x7FFF_FFFF, true, true, false),
            (0x7FFF_FFFF, 0, false, false, true),
            (0x8000_0001, 0, true, true, false),
            (0, 0x8000_0001, false, false, true),
            (0x8000_0000, 0, true, true, false),
            (0, 0x8000_0000, true, true, false),
        ];

        for (a, b, exp_lt, exp_le, exp_ge) in cases {
            assert_eq!(seq_lt(a, b), exp_lt, "seq_lt({a:#x}, {b:#x})");
            assert_eq!(seq_le(a, b), exp_le, "seq_le({a:#x}, {b:#x})");
            assert_eq!(seq_ge(a, b), exp_ge, "seq_ge({a:#x}, {b:#x})");
            assert_eq!(
                seq_lt(a, b),
                !seq_ge(a, b),
                "seq_lt/seq_ge complement for ({a:#x}, {b:#x})"
            );
            assert_eq!(
                seq_le(a, b),
                seq_lt(a, b) || a == b,
                "seq_le consistency for ({a:#x}, {b:#x})"
            );
        }
    }

    #[test]
    fn mock_config_and_connection_details_defaults_and_records() {
        assert_eq!(SMP_ID, 0x53);
        assert_eq!(SMP_HEADER_SIZE, 16);
        assert_eq!(INITIAL_SMP_WINDOW, 4);

        let cfg = SmpMockConfig::default();
        assert!(cfg.mars_supported);
        assert_eq!(cfg.prelogin_major_version, 16);
        assert_eq!(cfg.login_ack_tds_version, 0x74000004);
        assert!(!cfg.omit_reset_connection_ack);
        assert_eq!(cfg.split_smp_data_chunk_size, None);
        assert!(!cfg.emit_zero_byte_data_before_response);
        assert_eq!(cfg.stall_ack_on_sid, None);
        assert_eq!(cfg.stall_ack_release_after, None);
        assert_eq!(cfg.server_fin_after_response_on_sid, None);
        assert!(!cfg.empty_eom_after_response);
        assert_eq!(cfg.empty_eom_delay, None);

        let empty = SmpConnectionDetails::default();
        assert!(!empty.mars_negotiated);
        assert_eq!(empty.smp_syn_count, 0);
        assert_eq!(empty.smp_fin_count, 0);
        assert!(empty.fin_sids.is_empty());
        assert!(empty.fins_on_active_requests.is_empty());
        assert!(empty.opened_sids.is_empty());
        assert_eq!(empty.reset_connection_count, 0);
        assert!(empty.tds_packets.is_empty());
        assert!(empty.syn_windows.is_empty());
        assert!(empty.client_acks.is_empty());
        assert!(empty.protocol_violations.is_empty());
        assert!(empty.rpc_calls.is_empty());
        assert!(empty.tm_requests_beside_pending.is_empty());

        let record = SmpTdsPacketRecord {
            sid: 1,
            packet_type: 0x03,
            status: 0x09,
            length: 48,
            transaction_descriptor: Some((0x0102_0304_0506_0708, 1)),
        };
        let populated = SmpConnectionDetails {
            mars_negotiated: true,
            smp_syn_count: 1,
            smp_fin_count: 1,
            fin_sids: vec![1],
            fins_on_active_requests: vec![],
            opened_sids: vec![1],
            reset_connection_count: 1,
            tds_packets: vec![record.clone()],
            syn_windows: vec![(1, INITIAL_SMP_WINDOW)],
            client_acks: vec![(1, 0, INITIAL_SMP_WINDOW)],
            protocol_violations: vec![],
            rpc_calls: vec![(
                1,
                RpcProcCall {
                    proc_id: SP_PREPEXEC,
                    first_int: None,
                },
            )],
            tm_requests_beside_pending: vec![],
        };
        assert_ne!(populated, empty);
        assert_eq!(populated.tds_packets[0].sid, record.sid);
        assert_eq!(populated.tds_packets[0].packet_type, 0x03);
        assert_eq!(populated.tds_packets[0].status, 0x09);
        assert_eq!(populated.tds_packets[0].length, 48);
        assert_eq!(
            populated.tds_packets[0].transaction_descriptor,
            Some((0x0102_0304_0506_0708, 1))
        );
    }
}
