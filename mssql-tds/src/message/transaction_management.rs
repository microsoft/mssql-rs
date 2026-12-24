// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! TDS transaction management message types.
//!
//! Contains the wire-level request structures for `BEGIN`, `COMMIT`,
//! `ROLLBACK`, `SAVE`, and DTC operations sent via the TDS Transaction
//! Manager packet type.

use crate::connection::execution_context::ExecutionContext;
use crate::core::TdsResult;
use crate::error::Error::UsageError;
use crate::io::packet_writer::{PacketWriter, TdsPacketWriter};
use crate::message::headers::{TdsHeaders, TransactionDescriptorHeader, write_headers};
use crate::message::messages::PacketType::TransactionManager;
use crate::message::messages::{PacketType, Request};
use async_trait::async_trait;

const MAX_TRANSACTION_NAME_UNITS: usize = 32;

fn name_byte_length(name: Option<&str>) -> TdsResult<u8> {
    let units = name.map_or(0, |name| {
        name.encode_utf16()
            .take(MAX_TRANSACTION_NAME_UNITS + 1)
            .count()
    });
    if units > MAX_TRANSACTION_NAME_UNITS {
        return Err(UsageError(format!(
            "Transaction and savepoint names must not exceed {MAX_TRANSACTION_NAME_UNITS} UTF-16 code units."
        )));
    }
    // MS-TDS 2.2.6.9: B_VARBYTE counts UTF-16LE bytes, not code units.
    // See docs/protocols/spec-ambiguities.md for the server's identifier limit.
    Ok((units * 2) as u8)
}

async fn write_name(
    writer: &mut PacketWriter<'_>,
    name: Option<&str>,
    byte_length: u8,
) -> TdsResult<()> {
    writer.write_byte_async(byte_length).await?;
    if let Some(name) = name {
        writer.write_string_unicode_async(name).await?;
    }
    Ok(())
}

/// Parameters for creating a new transaction via `BEGIN TRANSACTION`.
#[derive(Debug, Clone)]
pub struct CreateTxnParams {
    /// Isolation level for the new transaction.
    pub level: TransactionIsolationLevel,
    /// Optional transaction name, at most 32 UTF-16 code units. This also applies
    /// when starting a new transaction as part of a commit or rollback request.
    pub name: Option<String>,
}

impl CreateTxnParams {
    async fn serialize(&self, writer: &mut PacketWriter<'_>, name_length: u8) -> TdsResult<()> {
        writer.write_byte_async(self.level.clone() as u8).await?;
        write_name(writer, self.name.as_deref(), name_length).await
    }
}

/// TDS transaction manager request type.
///
/// Each variant maps to a TDS `TM_*` request ID sent in the
/// transaction manager payload.
///
/// The driver rejects names exceeding 32 UTF-16 code units with a
/// [`UsageError`] before sending the request.
/// Empty savepoint names and explicitly empty rollback names produce the same
/// error variant.
#[repr(u16)]
pub enum TransactionManagementType {
    /// Retrieve the address of the Distributed Transaction Coordinator.
    GetDtcAddress = 0,
    /// Enlist the connection in a distributed transaction, or unenlist it.
    ///
    /// The payload is the opaque DTC propagation cookie, sent unchanged. It
    /// must not exceed 65,535 bytes; longer cookies are rejected with a
    /// [`UsageError`] before sending the request.
    ///
    /// An empty payload is not an enlistment: reference drivers send it to
    /// unenlist the connection from its distributed transaction.
    Propagate(Vec<u8>) = 1,
    /// Begin a new local transaction.
    Begin(CreateTxnParams) = 5,
    /// Promote a local transaction to a distributed transaction.
    Promote = 6,
    /// Commit the current transaction, optionally starting a new one.
    Commit {
        /// Name of the transaction to commit.
        name: Option<String>,
        /// If provided, a new transaction is started immediately after commit.
        create_txn_params: Option<CreateTxnParams>,
    } = 7,
    /// Roll back the current transaction (or to a savepoint), optionally starting a new one.
    Rollback {
        /// Nonempty savepoint or transaction name to roll back to.
        /// Use `None`, not an empty string, for an unnamed full rollback.
        name: Option<String>,
        /// If provided, a new transaction is started immediately after rollback.
        create_txn_params: Option<CreateTxnParams>,
    } = 8,
    /// Create a savepoint with a nonempty name within the current transaction.
    Save(String) = 9,
}

pub(crate) struct TransactionPayloadLengths {
    name: u8,
    next_name: u8,
    cookie: u16,
}

impl TransactionManagementType {
    /// Validates every length-prefixed field so a rejected request writes nothing.
    pub(crate) fn payload_lengths(&self) -> TdsResult<TransactionPayloadLengths> {
        let mut cookie = 0;
        let (name, next_name) = match self {
            Self::Begin(params) => (params.name.as_deref(), None),
            // A zero-length rollback name means full rollback (MS-TDS 2.2.6.9).
            Self::Rollback {
                name: Some(name), ..
            } if name.is_empty() => {
                return Err(UsageError(
                    "A named rollback requires a non-empty name.".to_string(),
                ));
            }
            Self::Commit {
                name,
                create_txn_params,
            }
            | Self::Rollback {
                name,
                create_txn_params,
            } => (
                name.as_deref(),
                create_txn_params
                    .as_ref()
                    .and_then(|params| params.name.as_deref()),
            ),
            Self::Save(name) => {
                if name.is_empty() {
                    return Err(UsageError("Savepoint name must be non-empty.".to_string()));
                }
                (Some(name.as_str()), None)
            }
            Self::Propagate(payload) => {
                // MS-TDS 2.2.6.9: the cookie is a US_VARBYTE with a USHORT byte count.
                cookie = u16::try_from(payload.len()).map_err(|_| {
                    UsageError(format!(
                        "Distributed transaction propagation cookies must not exceed {} bytes.",
                        u16::MAX
                    ))
                })?;
                (None, None)
            }
            Self::GetDtcAddress | Self::Promote => (None, None),
        };
        Ok(TransactionPayloadLengths {
            name: name_byte_length(name)?,
            next_name: name_byte_length(next_name)?,
            cookie,
        })
    }
}

/// SQL Server transaction isolation level.
///
/// Maps to the TDS isolation-level byte in `BEGIN TRANSACTION` requests.
#[repr(u8)]
#[derive(Debug, Clone)]
pub enum TransactionIsolationLevel {
    /// Keep the current isolation level (server default).
    NoChange = 0x00,
    /// Allows dirty reads.
    ReadUncommitted = 0x01,
    /// Default level — prevents dirty reads.
    ReadCommitted = 0x02,
    /// Prevents dirty and non-repeatable reads.
    RepeatableRead = 0x03,
    /// Full isolation — prevents phantom reads.
    Serializable = 0x04,
    /// Row-versioning-based isolation.
    Snapshot = 0x05,
}

/// `fBeginXact`, bit 0 of `XACT_FLAGS` (MS-TDS 2.2.6.9); the other bits are reserved.
const TM_BEGIN_NEW_XACT: u8 = 0x01;

pub(crate) struct TransactionManagementRequest {
    pub(crate) headers: Vec<TdsHeaders>,
    pub(crate) transaction_params: TransactionManagementType,
}

impl TransactionManagementRequest {
    pub fn new(
        transaction_params: TransactionManagementType,
        execution_context: &ExecutionContext,
    ) -> Self {
        let transaction_descriptor_header = TransactionDescriptorHeader::new(
            execution_context.get_transaction_descriptor(),
            execution_context.get_outstanding_requests(),
        );
        Self {
            headers: Vec::from([transaction_descriptor_header.into()]),
            transaction_params,
        }
    }
}

impl From<&TransactionManagementType> for u16 {
    fn from(value: &TransactionManagementType) -> Self {
        use super::transaction_management::TransactionManagementType::{
            Begin, Commit, GetDtcAddress, Promote, Propagate, Rollback, Save,
        };

        match value {
            GetDtcAddress => 0,
            Propagate(..) => 1,
            Begin(..) => 5,
            Promote => 6,
            Commit { .. } => 7,
            Rollback { .. } => 8,
            Save(..) => 9,
        }
    }
}

#[async_trait]
impl Request for TransactionManagementRequest {
    fn packet_type(&self) -> PacketType {
        TransactionManager
    }

    async fn serialize<'a, 'b>(&'a self, packet_writer: &'a mut PacketWriter<'b>) -> TdsResult<()>
    where
        'b: 'a,
    {
        let lengths = self.transaction_params.payload_lengths()?;
        write_headers(&self.headers, packet_writer).await?;
        packet_writer
            .write_u16_async(u16::from(&self.transaction_params))
            .await?;
        match &self.transaction_params {
            TransactionManagementType::GetDtcAddress => {
                packet_writer.write_u16_async(0).await?;
            }
            TransactionManagementType::Propagate(payload) => {
                // MS-TDS 2.2.6.9 US_VARBYTE; a zero length unenlists
                // (docs/protocols/spec-ambiguities.md).
                packet_writer.write_u16_async(lengths.cookie).await?;
                packet_writer.write_async(payload).await?;
            }
            TransactionManagementType::Begin(payload) => {
                payload.serialize(packet_writer, lengths.name).await?;
            }
            TransactionManagementType::Promote => (),
            TransactionManagementType::Commit {
                name,
                create_txn_params: new_transaction_metadata,
            }
            | TransactionManagementType::Rollback {
                name,
                create_txn_params: new_transaction_metadata,
            } => {
                write_name(packet_writer, name.as_deref(), lengths.name).await?;
                match new_transaction_metadata {
                    Some(new_transaction_metadata) => {
                        packet_writer.write_byte_async(TM_BEGIN_NEW_XACT).await?;
                        new_transaction_metadata
                            .serialize(packet_writer, lengths.next_name)
                            .await?;
                    }
                    None => {
                        packet_writer.write_byte_async(0).await?;
                    }
                }
            }
            TransactionManagementType::Save(payload) => {
                write_name(packet_writer, Some(payload), lengths.name).await?;
            }
        }
        packet_writer.finalize().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::packet_writer::tests::MockNetworkWriter;
    use futures::executor::block_on;

    const PACKET_HEADER_LEN: usize = 8;
    const ALL_HEADERS_LEN: usize = 22;

    /// The packet count and the request body after the packet headers and ALL_HEADERS.
    fn request_packets(transaction_params: TransactionManagementType) -> (usize, Vec<u8>) {
        let mut mock = MockNetworkWriter::new(4096);
        let mut writer = PacketWriter::new(PacketType::TransactionManager, &mut mock, None, None);
        let request =
            TransactionManagementRequest::new(transaction_params, &ExecutionContext::new());
        block_on(request.serialize(&mut writer)).unwrap();
        drop(writer);
        let (mut packets, mut payload, mut rest) = (0, Vec::new(), &mock.data[..]);
        while !rest.is_empty() {
            // MS-TDS 2.2.3.1: big-endian Length at bytes 2..4; Status bit 0x01 is EOM.
            let length = u16::from_be_bytes([rest[2], rest[3]]) as usize;
            assert_eq!(rest[1] & 0x01 == 0x01, rest.len() == length);
            payload.extend_from_slice(&rest[PACKET_HEADER_LEN..length]);
            rest = &rest[length..];
            packets += 1;
        }
        assert_eq!(&payload[..4], &(ALL_HEADERS_LEN as u32).to_le_bytes());
        (packets, payload.split_off(ALL_HEADERS_LEN))
    }

    fn request_body(transaction_params: TransactionManagementType) -> Vec<u8> {
        request_packets(transaction_params).1
    }

    #[test]
    fn propagate_writes_cookie_as_us_varbyte() {
        // MS-TDS 2.2.6.9: TM_PROPAGATE_XACT (1), then US_VARBYTE cookie bytes unchanged.
        assert_eq!(
            request_body(TransactionManagementType::Propagate(vec![
                0x00, 0xff, 0x80, 0x41, 0x00
            ])),
            [1, 0, 5, 0, 0x00, 0xff, 0x80, 0x41, 0x00]
        );
        // Unenlist request: zero-length cookie, as SqlClient's EnlistNull sends.
        assert_eq!(
            request_body(TransactionManagementType::Propagate(Vec::new())),
            [1, 0, 0, 0]
        );

        let cookie: Vec<u8> = (0..u16::MAX as usize).map(|i| (i % 251) as u8).collect();
        let (packets, body) = request_packets(TransactionManagementType::Propagate(cookie.clone()));
        assert!(packets > 1);
        let mut expected = vec![1, 0, 0xff, 0xff];
        expected.extend(cookie);
        assert_eq!(body, expected);
    }

    #[test]
    fn propagate_rejects_cookie_over_u16_before_writing() {
        let mut mock = MockNetworkWriter::new(4096);
        let mut writer = PacketWriter::new(PacketType::TransactionManager, &mut mock, None, None);
        let request = TransactionManagementRequest::new(
            TransactionManagementType::Propagate(vec![0; u16::MAX as usize + 1]),
            &ExecutionContext::new(),
        );
        let err = block_on(request.serialize(&mut writer)).unwrap_err();
        assert!(matches!(err, UsageError(message) if message.contains("65535 bytes")));
        assert_eq!(writer.position(), 0);
        drop(writer);
        assert!(mock.data.is_empty());
    }

    fn begin_new(name: Option<&str>) -> Option<CreateTxnParams> {
        Some(CreateTxnParams {
            level: TransactionIsolationLevel::ReadCommitted,
            name: name.map(str::to_string),
        })
    }

    #[test]
    fn transaction_names_use_utf16_byte_lengths() {
        use TransactionManagementType::{Begin, Commit, Rollback, Save};

        let name = "\u{00e9}\u{1f600}";
        let cases: [(TransactionManagementType, &[u8]); 4] = [
            (
                Begin(begin_new(Some(name)).unwrap()),
                &[5, 0, 2, 6, 0xe9, 0, 0x3d, 0xd8, 0, 0xde],
            ),
            (
                Commit {
                    name: Some(name.into()),
                    create_txn_params: begin_new(Some("\u{4e2d}")),
                },
                &[7, 0, 6, 0xe9, 0, 0x3d, 0xd8, 0, 0xde, 1, 2, 2, 0x2d, 0x4e],
            ),
            (
                Rollback {
                    name: Some(name.into()),
                    create_txn_params: begin_new(Some("\u{4e2d}")),
                },
                &[8, 0, 6, 0xe9, 0, 0x3d, 0xd8, 0, 0xde, 1, 2, 2, 0x2d, 0x4e],
            ),
            (Save(name.into()), &[9, 0, 6, 0xe9, 0, 0x3d, 0xd8, 0, 0xde]),
        ];

        for (request, expected) in cases {
            assert_eq!(request_body(request), expected);
        }
    }

    #[test]
    fn transaction_name_utf16_limit() {
        use TransactionManagementType::Save;

        for (name, unit_bytes, repeats) in [
            ("\u{4e2d}".repeat(32), &[0x2d, 0x4e][..], 32),
            ("\u{1f600}".repeat(16), &[0x3d, 0xd8, 0, 0xde][..], 16),
        ] {
            let mut expected = vec![9, 0, 64];
            expected.extend(unit_bytes.repeat(repeats));
            assert_eq!(request_body(Save(name)), expected);
        }

        for name in [
            "a".repeat(33),
            format!("{}a", "\u{1f600}".repeat(16)),
            "a".repeat(128),
        ] {
            let mut mock = MockNetworkWriter::new(4096);
            let mut writer =
                PacketWriter::new(PacketType::TransactionManager, &mut mock, None, None);
            let request = TransactionManagementRequest::new(Save(name), &ExecutionContext::new());
            let err = block_on(request.serialize(&mut writer)).unwrap_err();
            assert!(
                matches!(err, crate::error::Error::UsageError(message) if message.contains("32 UTF-16 code units"))
            );
            assert_eq!(writer.position(), 0);
            drop(writer);
            assert!(mock.data.is_empty());
        }
    }

    #[test]
    fn rollback_distinguishes_empty_from_absent_name() {
        assert_eq!(
            request_body(TransactionManagementType::Rollback {
                name: None,
                create_txn_params: None,
            }),
            [8, 0, 0, 0]
        );

        let mut mock = MockNetworkWriter::new(4096);
        let mut writer = PacketWriter::new(PacketType::TransactionManager, &mut mock, None, None);
        let request = TransactionManagementRequest::new(
            TransactionManagementType::Rollback {
                name: Some(String::new()),
                create_txn_params: begin_new(Some("new")),
            },
            &ExecutionContext::new(),
        );
        let err = block_on(request.serialize(&mut writer)).unwrap_err();
        assert!(
            matches!(err, UsageError(message) if message == "A named rollback requires a non-empty name.")
        );
        assert_eq!(writer.position(), 0);
        drop(writer);
        assert!(mock.data.is_empty());
    }

    #[test]
    fn end_transaction_requests_set_begin_xact_as_bit_zero() {
        // XACT_NAME, XACT_FLAGS, then ISOLATION_LEVEL and BEGIN_XACT_NAME only
        // when fBeginXact is set.
        let cases: [(Option<&str>, Option<CreateTxnParams>, &[u8]); 4] = [
            (None, None, &[0x00, 0x00]),
            (Some("ab"), None, &[0x04, b'a', 0, b'b', 0, 0x00]),
            (None, begin_new(None), &[0x00, 0x01, 0x02, 0x00]),
            (
                Some("ab"),
                begin_new(Some("c")),
                &[0x04, b'a', 0, b'b', 0, 0x01, 0x02, 0x02, b'c', 0],
            ),
        ];
        for (name, create_txn_params, payload) in cases {
            for (request_type, params) in [
                (
                    7u16,
                    TransactionManagementType::Commit {
                        name: name.map(str::to_string),
                        create_txn_params: create_txn_params.clone(),
                    },
                ),
                (
                    8u16,
                    TransactionManagementType::Rollback {
                        name: name.map(str::to_string),
                        create_txn_params: create_txn_params.clone(),
                    },
                ),
            ] {
                let mut expected = request_type.to_le_bytes().to_vec();
                expected.extend_from_slice(payload);
                assert_eq!(
                    request_body(params),
                    expected,
                    "request {request_type}, name {name:?}, begin {create_txn_params:?}"
                );
            }
        }
    }
}
