// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Session Multiplex Protocol 16-byte header (`MC-SMP 2.2.1–2.2.5`).

use byteorder::{ByteOrder, LittleEndian};

use crate::core::TdsResult;
use crate::error::Error;

/// `MC-SMP 2.2.1`: SMP packet magic identifier (`SMID`).
pub(crate) const SMP_ID: u8 = 0x53;

/// `MC-SMP 2.2`: fixed SMP header length in bytes.
pub(crate) const SMP_HEADER_SIZE: usize = 16;

/// `MC-SMP 3.1.3.1` & `3.1.5.2.1`: initial per-session receive/send window.
pub(crate) const INITIAL_SMP_WINDOW: u32 = 4;

/// Maximum accepted inbound SMP frame length (header + payload).
///
/// SQL Server emits one TDS packet per SMP `DATA` frame (`<= 32_768 + 16`),
/// while `[MC-SMP]` permits coalesced payloads. Capping at 256 KiB + header
/// supports multi-packet coalescing while rejecting pathological `u32` lengths
/// before payload allocation.
pub(crate) const MAX_SMP_FRAME_LENGTH: usize = 256 * 1024 + SMP_HEADER_SIZE;

/// `MC-SMP 2.2.1.1`: mutually exclusive single-bit SMP control flags.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SmpFlags {
    /// `0x01`: open a new SMP session (`MC-SMP 2.2.2`).
    Syn = 0x01,
    /// `0x02`: advertise an updated receive window (`MC-SMP 2.2.3`).
    Ack = 0x02,
    /// `0x04`: terminate an SMP session (`MC-SMP 2.2.4`).
    Fin = 0x04,
    /// `0x08`: carry higher-layer TDS payload (`MC-SMP 2.2.5`).
    Data = 0x08,
}

impl SmpFlags {
    /// Parses a single-bit SMP control flag byte (`MC-SMP 2.2.1.1`).
    pub(crate) fn from_byte(value: u8) -> TdsResult<Self> {
        match value {
            0x01 => Ok(Self::Syn),
            0x02 => Ok(Self::Ack),
            0x04 => Ok(Self::Fin),
            0x08 => Ok(Self::Data),
            other => Err(Error::ProtocolError(format!(
                "Invalid SMP control flags: 0x{other:02x} (MC-SMP 2.2.1.1 requires exactly one of SYN/ACK/FIN/DATA)"
            ))),
        }
    }
}

/// Decoded 16-byte SMP packet header (`MC-SMP 2.2.1`, all fields little-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SmpHeader {
    pub(crate) flags: SmpFlags,
    pub(crate) sid: u16,
    /// Total SMP packet length including the 16-byte header (`MC-SMP 2.2.1`).
    pub(crate) length: u32,
    pub(crate) seqnum: u32,
    pub(crate) wndw: u32,
}

impl SmpHeader {
    pub(crate) fn syn(sid: u16, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Syn,
            sid,
            length: SMP_HEADER_SIZE as u32,
            seqnum: 0,
            wndw,
        }
    }

    pub(crate) fn ack(sid: u16, seqnum: u32, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Ack,
            sid,
            length: SMP_HEADER_SIZE as u32,
            seqnum,
            wndw,
        }
    }

    pub(crate) fn fin(sid: u16, seqnum: u32, wndw: u32) -> Self {
        Self {
            flags: SmpFlags::Fin,
            sid,
            length: SMP_HEADER_SIZE as u32,
            seqnum,
            wndw,
        }
    }

    pub(crate) fn data(sid: u16, payload_len: usize, seqnum: u32, wndw: u32) -> TdsResult<Self> {
        let total = SMP_HEADER_SIZE
            .checked_add(payload_len)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| {
                Error::ProtocolError(format!(
                    "SMP DATA payload length {payload_len} overflows u32 LENGTH"
                ))
            })?;
        Ok(Self {
            flags: SmpFlags::Data,
            sid,
            length: total,
            seqnum,
            wndw,
        })
    }

    /// Payload length in bytes (`LENGTH - 16`, `MC-SMP 2.2.5`).
    pub(crate) fn payload_len(&self) -> usize {
        (self.length as usize).saturating_sub(SMP_HEADER_SIZE)
    }

    /// Encodes the 16-byte little-endian SMP header (`MC-SMP 2` & `2.2.1`).
    pub(crate) fn encode(&self, out: &mut [u8; SMP_HEADER_SIZE]) {
        out[0] = SMP_ID;
        out[1] = self.flags as u8;
        LittleEndian::write_u16(&mut out[2..4], self.sid);
        LittleEndian::write_u32(&mut out[4..8], self.length);
        LittleEndian::write_u32(&mut out[8..12], self.seqnum);
        LittleEndian::write_u32(&mut out[12..16], self.wndw);
    }

    /// Encodes this header followed by `payload` into one owned SMP frame buffer.
    #[cfg(test)]
    pub(crate) fn encode_with_payload(&self, payload: &[u8]) -> Vec<u8> {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        self.encode(&mut raw);
        let mut out = Vec::with_capacity(SMP_HEADER_SIZE + payload.len());
        out.extend_from_slice(&raw);
        out.extend_from_slice(payload);
        out
    }

    /// Decodes and validates a 16-byte SMP header before any payload allocation
    /// (`MC-SMP 2.2.1–2.2.5`, `3.1.7`).
    pub(crate) fn decode(bytes: &[u8; SMP_HEADER_SIZE]) -> TdsResult<Self> {
        if bytes[0] != SMP_ID {
            return Err(Error::ProtocolError(format!(
                "Invalid SMP SMID: expected 0x{SMP_ID:02x}, got 0x{:02x}",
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
                    return Err(Error::ProtocolError(format!(
                        "Invalid SMP {:?} LENGTH: expected {SMP_HEADER_SIZE}, got {length}",
                        flags
                    )));
                }
            }
            SmpFlags::Data => {
                if (length as usize) < SMP_HEADER_SIZE {
                    return Err(Error::ProtocolError(format!(
                        "Invalid SMP DATA LENGTH: {length} < {SMP_HEADER_SIZE}"
                    )));
                }
                if (length as usize) > MAX_SMP_FRAME_LENGTH {
                    return Err(Error::ProtocolError(format!(
                        "SMP DATA LENGTH {length} exceeds maximum supported frame size {MAX_SMP_FRAME_LENGTH}"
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent fixed-bytes oracle for MC-SMP 4.1 (Opening a Session — SYN).
    #[test]
    fn syn_matches_spec_4_1_bytes() {
        let expected: [u8; 16] = [
            0x53, // SMID = 0x53
            0x01, // FLAGS = SYN
            0x00, 0x00, // SID = 0x0000 (LE)
            0x10, 0x00, 0x00, 0x00, // LENGTH = 0x00000010 (LE)
            0x00, 0x00, 0x00, 0x00, // SEQNUM = 0x00000000 (LE)
            0x04, 0x00, 0x00, 0x00, // WNDW = 0x00000004 (LE)
        ];

        let mut encoded = [0u8; 16];
        SmpHeader::syn(0, 4).encode(&mut encoded);
        assert_eq!(encoded, expected);

        let decoded = SmpHeader::decode(&expected).expect("valid SYN");
        assert_eq!(decoded, SmpHeader::syn(0, 4));
        assert_eq!(decoded.payload_len(), 0);
    }

    /// Independent fixed-bytes oracle for MC-SMP 4.2 (Update Window — ACK).
    #[test]
    fn ack_matches_spec_4_2_bytes() {
        let expected: [u8; 16] = [
            0x53, // SMID
            0x02, // FLAGS = ACK
            0x05, 0x00, // SID = 5
            0x10, 0x00, 0x00, 0x00, // LENGTH = 16
            0x10, 0x00, 0x00, 0x00, // SEQNUM = 0x10
            0x12, 0x00, 0x00, 0x00, // WNDW = 0x12
        ];

        let mut encoded = [0u8; 16];
        SmpHeader::ack(5, 0x10, 0x12).encode(&mut encoded);
        assert_eq!(encoded, expected);

        let decoded = SmpHeader::decode(&expected).expect("valid ACK");
        assert_eq!(decoded, SmpHeader::ack(5, 0x10, 0x12));
        assert_eq!(decoded.payload_len(), 0);
    }

    /// Independent fixed-bytes oracle for MC-SMP 4.3 (First Command — DATA).
    #[test]
    fn data_matches_spec_4_3_bytes() {
        let expected: [u8; 16] = [
            0x53, // SMID
            0x08, // FLAGS = DATA
            0x05, 0x00, // SID = 5
            0x60, 0x00, 0x00, 0x00, // LENGTH = 0x60 (16 + 80)
            0x01, 0x00, 0x00, 0x00, // SEQNUM = 1
            0x04, 0x00, 0x00, 0x00, // WNDW = 4
        ];

        let hdr = SmpHeader::data(5, 80, 1, 4).expect("valid DATA header");
        let mut encoded = [0u8; 16];
        hdr.encode(&mut encoded);
        assert_eq!(encoded, expected);

        let decoded = SmpHeader::decode(&expected).expect("valid DATA");
        assert_eq!(decoded, hdr);
        assert_eq!(decoded.payload_len(), 80);
    }

    /// Independent fixed-bytes oracle for MC-SMP 4.4 (Closing a Session — FIN).
    #[test]
    fn fin_matches_spec_4_4_bytes() {
        let expected: [u8; 16] = [
            0x53, // SMID
            0x04, // FLAGS = FIN
            0x05, 0x00, // SID = 5
            0x10, 0x00, 0x00, 0x00, // LENGTH = 16
            0x23, 0x00, 0x00, 0x00, // SEQNUM = 0x23
            0x13, 0x00, 0x00, 0x00, // WNDW = 0x13
        ];

        let mut encoded = [0u8; 16];
        SmpHeader::fin(5, 0x23, 0x13).encode(&mut encoded);
        assert_eq!(encoded, expected);

        let decoded = SmpHeader::decode(&expected).expect("valid FIN");
        assert_eq!(decoded, SmpHeader::fin(5, 0x23, 0x13));
    }

    /// Verify multi-byte LE ordering across non-symmetric byte patterns.
    #[test]
    fn encode_decode_fixed_bytes() {
        let expected: [u8; 16] = [
            0x53, // SMID
            0x08, // DATA
            0x34, 0x12, // SID = 0x1234
            0x78, 0x56, 0x01, 0x00, // LENGTH = 0x0001_5678
            0xef, 0xcd, 0xab, 0x89, // SEQNUM = 0x89ab_cdef
            0x04, 0x03, 0x02, 0x01, // WNDW = 0x0102_0304
        ];

        let decoded = SmpHeader::decode(&expected).expect("valid LE header");
        assert_eq!(decoded.sid, 0x1234);
        assert_eq!(decoded.length, 0x0001_5678);
        assert_eq!(decoded.payload_len(), 0x0001_5668);
        assert_eq!(decoded.seqnum, 0x89ab_cdef);
        assert_eq!(decoded.wndw, 0x0102_0304);

        let mut reencoded = [0u8; 16];
        decoded.encode(&mut reencoded);
        assert_eq!(reencoded, expected);
    }

    #[test]
    fn rejects_invalid_smid() {
        let mut raw = [0u8; 16];
        SmpHeader::syn(0, 4).encode(&mut raw);
        raw[0] = 0x52;
        assert!(matches!(
            SmpHeader::decode(&raw),
            Err(Error::ProtocolError(_))
        ));
    }

    #[test]
    fn rejects_invalid_and_combined_flags() {
        // MC-SMP 3.1.5.1 accepts only the four single values, so an unused bit is invalid alone
        // and beside each defined flag rather than ignored.
        let unused = [0x10u8, 0x20, 0x40, 0x80]
            .into_iter()
            .flat_map(|bit| [bit, bit | 0x01, bit | 0x02, bit | 0x04, bit | 0x08]);
        for bad_flags in [0x00u8, 0x03, 0x05, 0x06, 0x09, 0x0a, 0x0c, 0x0f, 0xff]
            .into_iter()
            .chain(unused)
        {
            let mut raw = [0u8; 16];
            raw[0] = SMP_ID;
            raw[1] = bad_flags;
            LittleEndian::write_u32(&mut raw[4..8], 16);
            match SmpHeader::decode(&raw) {
                Err(Error::ProtocolError(message)) => assert!(
                    message.starts_with(&format!("Invalid SMP control flags: 0x{bad_flags:02x} ")),
                    "flags 0x{bad_flags:02x} rejected by another check: {message}"
                ),
                other => panic!("flags 0x{bad_flags:02x} should be rejected, got {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_length_below_header() {
        for len in [0u32, 1, 15] {
            let mut raw = [0u8; 16];
            raw[0] = SMP_ID;
            raw[1] = SmpFlags::Data as u8;
            LittleEndian::write_u32(&mut raw[4..8], len);
            assert!(matches!(
                SmpHeader::decode(&raw),
                Err(Error::ProtocolError(_))
            ));
        }

        // Zero-byte DATA (LENGTH == 16) is valid per MC-SMP 2.2.5
        let mut zero_data = [0u8; 16];
        zero_data[0] = SMP_ID;
        zero_data[1] = SmpFlags::Data as u8;
        LittleEndian::write_u32(&mut zero_data[4..8], 16);
        let decoded = SmpHeader::decode(&zero_data).expect("zero-byte DATA valid");
        assert_eq!(decoded.payload_len(), 0);

        // Control packets MUST have LENGTH == 16 (MC-SMP 2.2.2–2.2.4)
        for flag in [SmpFlags::Syn, SmpFlags::Ack, SmpFlags::Fin] {
            for bad_len in [0u32, 15, 17, 32] {
                let mut raw = [0u8; 16];
                raw[0] = SMP_ID;
                raw[1] = flag as u8;
                LittleEndian::write_u32(&mut raw[4..8], bad_len);
                assert!(
                    matches!(SmpHeader::decode(&raw), Err(Error::ProtocolError(_))),
                    "{flag:?} with length {bad_len} must be rejected"
                );
            }
        }
    }

    #[test]
    fn rejects_oversized_frame_length() {
        let mut at_max = [0u8; 16];
        at_max[0] = SMP_ID;
        at_max[1] = SmpFlags::Data as u8;
        LittleEndian::write_u32(&mut at_max[4..8], MAX_SMP_FRAME_LENGTH as u32);
        let decoded = SmpHeader::decode(&at_max).expect("exact MAX_SMP_FRAME_LENGTH allowed");
        assert_eq!(decoded.length as usize, MAX_SMP_FRAME_LENGTH);

        for bad_len in [(MAX_SMP_FRAME_LENGTH + 1) as u32, u32::MAX] {
            let mut raw = [0u8; 16];
            raw[0] = SMP_ID;
            raw[1] = SmpFlags::Data as u8;
            LittleEndian::write_u32(&mut raw[4..8], bad_len);
            assert!(
                matches!(SmpHeader::decode(&raw), Err(Error::ProtocolError(_))),
                "length {bad_len} must be rejected"
            );
        }
    }

    #[test]
    fn data_validates_u32_length_bounds() {
        let max_payload = (u32::MAX as usize) - SMP_HEADER_SIZE;
        let hdr = SmpHeader::data(5, max_payload, 1, 4).expect("exact u32::MAX length fits");
        assert_eq!(hdr.length, u32::MAX);
        assert_eq!(hdr.payload_len(), max_payload);

        for bad_len in [max_payload + 1, usize::MAX] {
            assert!(
                matches!(
                    SmpHeader::data(5, bad_len, 1, 4),
                    Err(Error::ProtocolError(_))
                ),
                "payload length {bad_len} must overflow u32 LENGTH"
            );
        }
    }
}
