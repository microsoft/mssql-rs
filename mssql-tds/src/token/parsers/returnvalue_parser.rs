// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use async_trait::async_trait;

use super::super::tokenitems::ReturnValueStatus;
use super::super::tokens::{ReturnValueToken, Tokens};
use super::common::{TokenParser, buffered_utf16};
use crate::{core::TdsResult, io::packet_reader::TdsPacketReader};
use crate::{
    datatypes::{
        decoder::{GenericDecoder, SqlTypeDecode},
        sqldatatypes::{TdsDataType, TypeInfo, read_type_info},
    },
    io::token_stream::ParserContext,
    query::metadata::ColumnMetadata,
};

const FLAG_ENCRYPTED: u16 = 0x0800;

pub(crate) struct ReturnValueTokenParser<T>
where
    T: SqlTypeDecode,
{
    decoder: T,
}

impl<T: SqlTypeDecode + Default> Default for ReturnValueTokenParser<T> {
    fn default() -> Self {
        Self {
            decoder: T::default(),
        }
    }
}

/// Parses a RETURNVALUE payload (the bytes after the token type, laid out as
/// [MS-TDS] 2.2.7.19 defines it) from `bytes`, returning the token and the
/// payload length consumed.
///
/// Only unencrypted values of a fixed-length type or of a type whose TYPE_INFO
/// is one length byte (INTN, FLTN, BITN, MONEYN, DATETIMN, GUID) are handled,
/// through the buffered decoder row reads use. `None` for anything else, an
/// incomplete token, or a name that is not valid UTF-16, so
/// [`ReturnValueTokenParser`] reads it and reports any error.
pub(crate) fn buffered_return_value_token(bytes: &[u8]) -> Option<(ReturnValueToken, usize)> {
    let param_ordinal = u16::from_le_bytes(bytes.get(..2)?.try_into().ok()?);
    let name_end = 3 + usize::from(*bytes.get(2)?) * 2;
    let param_name = buffered_utf16(bytes.get(3..name_end)?)?;
    let fixed = bytes.get(name_end..name_end + 8)?;
    let status = ReturnValueStatus::from(fixed[0]);
    let user_type = u32::from_le_bytes(fixed[1..5].try_into().ok()?);
    let flags = u16::from_le_bytes(fixed[5..7].try_into().ok()?);
    if flags & FLAG_ENCRYPTED != 0 {
        return None;
    }
    let data_type = TdsDataType::try_from(fixed[7]).ok()?;
    let mut offset = name_end + 8;
    let type_info = match data_type {
        TdsDataType::IntN
        | TdsDataType::FltN
        | TdsDataType::BitN
        | TdsDataType::MoneyN
        | TdsDataType::DateTimeN
        | TdsDataType::Guid => {
            let length = usize::from(*bytes.get(offset)?);
            offset += 1;
            TypeInfo::var_len(data_type, length).ok()?
        }
        _ => TypeInfo::fixed_len(data_type).ok()?,
    };
    let column_metadata = ColumnMetadata {
        user_type,
        flags,
        data_type,
        type_info,
        column_name: param_name.clone(),
        multi_part_name: None,
        crypto_metadata: None,
    };
    let (value, used) = GenericDecoder::default()
        .try_decode_buffered(bytes.get(offset..)?, &column_metadata)
        .ok()??;
    Some((
        ReturnValueToken {
            param_ordinal,
            param_name,
            value,
            column_metadata: Box::new(column_metadata),
            status,
        },
        offset + used,
    ))
}

#[async_trait]
impl<T: SqlTypeDecode + Sync, P: TdsPacketReader + Send + Sync> TokenParser<P>
    for ReturnValueTokenParser<T>
{
    async fn parse(&self, reader: &mut P, _context: &ParserContext) -> TdsResult<Tokens> {
        let param_ordinal = reader.read_uint16().await?;
        let param_name_length = reader.read_byte().await?;
        let byte_length = (param_name_length as usize).checked_mul(2).ok_or_else(|| {
            crate::error::Error::ProtocolError(format!(
                "Parameter name length overflow: {param_name_length}"
            ))
        })?;
        let param_name = reader.read_unicode_with_byte_length(byte_length).await?;
        let status_byte = reader.read_byte().await?;
        let status = ReturnValueStatus::from(status_byte);
        let user_type = reader.read_uint32().await?;
        let flags = reader.read_uint16().await?;
        let tds_type = reader.read_byte().await?;
        let type_info = read_type_info(reader, TdsDataType::try_from(tds_type)?).await?;

        // Per [MS-TDS] an encrypted RETURNVALUE is laid out as
        // `TYPE_INFO || CryptoMetaData || Value`, where `TYPE_INFO` is the
        // encrypted wire type (`varbinary`) and `CryptoMetaData` carries the
        // base (plaintext) type plus cipher parameters. RETURNVALUE carries no
        // CEK table, so `parse_crypto_metadata` is called with
        // `has_cek_table = false`. The value on the wire is the ciphertext; it
        // is decoded below as `varbinary` and decrypted by the connection, which
        // holds the parameter's column encryption key (an encrypted output
        // parameter reuses the CEK resolved when the matching input parameter
        // was encrypted).
        let crypto_metadata = if flags & FLAG_ENCRYPTED != 0 {
            Some(super::colmetadata_parser::parse_crypto_metadata(reader, false).await?)
        } else {
            None
        };

        let column_metadata = ColumnMetadata {
            user_type,
            flags,
            data_type: TdsDataType::try_from(tds_type)?,
            type_info,
            column_name: param_name.clone(),
            multi_part_name: None,
            crypto_metadata,
        };
        // For an encrypted parameter this decodes the ciphertext as `varbinary`
        // (the wire type); the connection then decrypts it into the real value.
        // For a plaintext parameter it decodes the value directly.
        let value = self.decoder.decode(reader, &column_metadata).await?;

        Ok(Tokens::from(ReturnValueToken {
            param_ordinal,
            param_name,
            value,
            column_metadata: Box::new(column_metadata),
            status,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::packet_reader::TdsPacketReader;
    use crate::message::messages::PacketType;
    use crate::test_packet_support::{
        TestPacketBuilder, create_network_transport_with_data, encode_utf16_le,
    };

    /// A RETURNVALUE payload laid out per [MS-TDS] 2.2.7.19, without the token
    /// type byte. `rest` is TYPE_INFO's variable part followed by the value.
    fn payload(name: &str, status: u8, flags: u16, type_byte: u8, rest: &[u8]) -> Vec<u8> {
        let name = encode_utf16_le(name);
        let mut bytes = 3_u16.to_le_bytes().to_vec();
        bytes.push(u8::try_from(name.len() / 2).unwrap());
        bytes.extend_from_slice(&name);
        bytes.push(status);
        bytes.extend_from_slice(&0x50_u32.to_le_bytes());
        bytes.extend_from_slice(&flags.to_le_bytes());
        bytes.push(type_byte);
        bytes.extend_from_slice(rest);
        bytes
    }

    fn int_payload(value: i32) -> Vec<u8> {
        let mut rest = vec![4, 4];
        rest.extend_from_slice(&value.to_le_bytes());
        payload("@handle", 0x01, 0, TdsDataType::IntN as u8, &rest)
    }

    /// The async parser's token, and the byte it left unread.
    async fn parse_async(bytes: &[u8]) -> TdsResult<(ReturnValueToken, u8)> {
        const SENTINEL: u8 = 0xA5;
        let mut packet = TestPacketBuilder::new(PacketType::TabularResult);
        packet.append_bytes(bytes);
        packet.append_bytes(&[SENTINEL]);
        let mut reader = create_network_transport_with_data(&packet.build());
        let Tokens::ReturnValue(token) = ReturnValueTokenParser::<GenericDecoder>::default()
            .parse(&mut reader, &ParserContext::default())
            .await?
        else {
            panic!("expected RETURNVALUE");
        };
        Ok((token, reader.read_byte().await?))
    }

    /// Every type the buffered parser accepts, including NULL for each nullable
    /// one: `(type, TYPE_INFO variable part and value)`.
    fn supported_cases() -> Vec<(TdsDataType, Vec<u8>)> {
        let le = |value: &[u8], prefix: &[u8]| [prefix, value].concat();
        vec![
            (TdsDataType::Int1, vec![0xfe]),
            (TdsDataType::Bit, vec![1]),
            (TdsDataType::Int2, (-2_i16).to_le_bytes().to_vec()),
            (TdsDataType::Int4, (-3_i32).to_le_bytes().to_vec()),
            (TdsDataType::Int8, (-4_i64).to_le_bytes().to_vec()),
            (TdsDataType::Flt4, 1.5_f32.to_le_bytes().to_vec()),
            (TdsDataType::Flt8, (-2.25_f64).to_le_bytes().to_vec()),
            (TdsDataType::Money4, 12_345_i32.to_le_bytes().to_vec()),
            (
                TdsDataType::Money,
                [1_i32, -7].map(i32::to_le_bytes).concat(),
            ),
            (
                TdsDataType::DateTim4,
                [45_000_u16, 600].map(u16::to_le_bytes).concat(),
            ),
            (
                TdsDataType::DateTime,
                le(&300_u32.to_le_bytes(), &45_000_i32.to_le_bytes()),
            ),
            (TdsDataType::IntN, vec![1, 1, 0xfe]),
            (TdsDataType::IntN, le(&(-2_i16).to_le_bytes(), &[2, 2])),
            (TdsDataType::IntN, le(&(-3_i32).to_le_bytes(), &[4, 4])),
            (TdsDataType::IntN, le(&(-4_i64).to_le_bytes(), &[8, 8])),
            (TdsDataType::IntN, vec![4, 0]),
            (TdsDataType::FltN, le(&1.5_f32.to_le_bytes(), &[4, 4])),
            (TdsDataType::FltN, le(&(-2.25_f64).to_le_bytes(), &[8, 8])),
            (TdsDataType::FltN, vec![8, 0]),
            (TdsDataType::BitN, vec![1, 1, 1]),
            (TdsDataType::BitN, vec![1, 1, 0]),
            (TdsDataType::BitN, vec![1, 0]),
            (TdsDataType::MoneyN, le(&12_345_i32.to_le_bytes(), &[4, 4])),
            (
                TdsDataType::MoneyN,
                le(&[1_i32, -7].map(i32::to_le_bytes).concat(), &[8, 8]),
            ),
            (TdsDataType::MoneyN, vec![8, 0]),
            (
                TdsDataType::DateTimeN,
                le(&[45_000_u16, 600].map(u16::to_le_bytes).concat(), &[4, 4]),
            ),
            (
                TdsDataType::DateTimeN,
                le(&[45_000_u32, 300].map(u32::to_le_bytes).concat(), &[8, 8]),
            ),
            (TdsDataType::DateTimeN, vec![8, 0]),
            (
                TdsDataType::Guid,
                le(&(0..16).collect::<Vec<u8>>(), &[16, 16]),
            ),
            (TdsDataType::Guid, vec![16, 0]),
        ]
    }

    #[tokio::test]
    async fn buffered_return_value_matches_the_async_parser_for_every_supported_type() {
        for (data_type, rest) in supported_cases() {
            for (name, status, flags) in [
                ("@handle", 0x01, 0x0001),
                ("", 0x02, 0),
                ("@p\u{e9}", 0x01, 0),
            ] {
                let bytes = payload(name, status, flags, data_type as u8, &rest);
                let (buffered, used) = buffered_return_value_token(&bytes)
                    .unwrap_or_else(|| panic!("{data_type:?} {rest:?} left to async"));
                let (parsed, next) = parse_async(&bytes).await.unwrap();
                assert_eq!(used, bytes.len(), "{data_type:?} {rest:?}");
                assert_eq!(
                    next, 0xA5,
                    "{data_type:?} {rest:?}: the async parser read a different length"
                );
                assert_eq!(
                    format!("{buffered:?}"),
                    format!("{parsed:?}"),
                    "{data_type:?} {rest:?}"
                );
            }
        }
    }

    #[test]
    fn buffered_return_value_decodes_the_wire_fields() {
        let (token, _) = buffered_return_value_token(&int_payload(-9)).unwrap();
        assert_eq!(token.param_ordinal, 3);
        assert_eq!(token.param_name, "@handle");
        assert_eq!(token.status, ReturnValueStatus::OutputParam);
        assert_eq!(token.column_metadata.user_type, 0x50);
        assert!(matches!(
            token.value,
            crate::datatypes::column_values::ColumnValues::Int(-9)
        ));
    }

    #[test]
    fn buffered_return_value_leaves_a_truncated_token_to_the_async_parser() {
        let guid = payload(
            "@g",
            0x01,
            0,
            TdsDataType::Guid as u8,
            &[[16, 16].as_slice(), &[7; 16]].concat(),
        );
        for whole in [int_payload(9), guid] {
            for end in 0..whole.len() {
                assert!(
                    buffered_return_value_token(&whole[..end]).is_none(),
                    "prefix {end}"
                );
            }
        }
    }

    #[test]
    fn buffered_return_value_leaves_encrypted_and_other_types_to_the_async_parser() {
        let mut encrypted = vec![4, 4];
        encrypted.extend_from_slice(&9_i32.to_le_bytes());
        let mut nvarchar = vec![0x40, 0x1f, 0x09, 0x04, 0xd0, 0x00, 0x34];
        nvarchar.extend_from_slice(&2_u16.to_le_bytes());
        nvarchar.extend_from_slice(&[b'x', 0]);
        let mut varbinary = 8_000_u16.to_le_bytes().to_vec();
        varbinary.extend_from_slice(&1_u16.to_le_bytes());
        varbinary.push(0xab);
        let cases = [
            (0x0800, TdsDataType::IntN as u8, encrypted),
            (0, TdsDataType::NVarChar as u8, nvarchar),
            (0, TdsDataType::BigVarBinary as u8, varbinary),
            (0, TdsDataType::DecimalN as u8, vec![17, 18, 0, 0]),
            (0, TdsDataType::DateN as u8, vec![3, 1, 2, 3]),
            (0, TdsDataType::TimeN as u8, vec![7, 0]),
            (0, TdsDataType::Void as u8, Vec::new()),
            (0, 0xEE, vec![4, 4, 9, 0, 0, 0]),
        ];
        // A DONEPROC follows, as in a real stream, so a misread TYPE_INFO
        // cannot hide behind a short buffer.
        let done_proc = [[0xFE].as_slice(), &[0; 12]].concat();
        for (flags, type_byte, rest) in cases {
            let mut bytes = payload("@p", 0x01, flags, type_byte, &rest);
            bytes.extend_from_slice(&done_proc);
            assert!(
                buffered_return_value_token(&bytes).is_none(),
                "type {type_byte:#x}"
            );
        }
    }

    /// Malformed values the async parser rejects are left to it, so it reports
    /// the error.
    #[tokio::test]
    async fn buffered_return_value_leaves_malformed_values_to_the_async_parser() {
        let bad_length = payload("@p", 0x01, 0, TdsDataType::IntN as u8, &[4, 3, 1, 2, 3]);
        assert!(buffered_return_value_token(&bad_length).is_none());
        assert!(parse_async(&bad_length).await.is_err());

        let mut lone_surrogate = int_payload(9);
        lone_surrogate[3..5].copy_from_slice(&0xD800_u16.to_le_bytes());
        assert!(buffered_return_value_token(&lone_surrogate).is_none());
    }
}
