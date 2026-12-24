// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Prepared execution and statement lookup over RPC (MS-TDS 2.2.6.6):
//! `sp_prepare` and `sp_prepexec` prepare a registered query under a handle
//! that `sp_execute` runs and `sp_unprepare` frees, and `sp_executesql`
//! parses its `@stmt` parameter for an exact lookup.

use std::collections::HashMap;
use std::time::Duration;

use bytes::BytesMut;

use crate::protocol::{
    INTN, MAX_BOUNDED_STRING_BYTES, PacketType, ProtocolError, build_done_response,
    build_procedure_done_response, build_procedure_error_done_response,
    build_procedure_prepare_response, build_procedure_results_with_handle, check_request_body,
};
use crate::query_response::{QueryRegistry, RPC_DELAY_KEY};

/// `sp_cursor`'s `ProcID` (MS-TDS 2.2.6.6).
const SP_CURSOR: u16 = 1;
/// `sp_cursoropen`'s `ProcID`.
const SP_CURSOROPEN: u16 = 2;
/// `sp_cursorprepare`'s `ProcID`.
const SP_CURSORPREPARE: u16 = 3;
/// `sp_cursorexecute`'s `ProcID`.
const SP_CURSOREXECUTE: u16 = 4;
/// `sp_cursorprepexec`'s `ProcID`.
const SP_CURSORPREPEXEC: u16 = 5;
/// `sp_cursorunprepare`'s `ProcID`.
const SP_CURSORUNPREPARE: u16 = 6;
/// `sp_cursorfetch`'s `ProcID`.
const SP_CURSORFETCH: u16 = 7;
/// `sp_cursoroption`'s `ProcID`.
const SP_CURSOROPTION: u16 = 8;
/// `sp_cursorclose`'s `ProcID`.
const SP_CURSORCLOSE: u16 = 9;
/// `sp_executesql`'s `ProcID` (MS-TDS 2.2.6.6).
const SP_EXECUTESQL: u16 = 10;
/// `sp_prepare`'s `ProcID` (MS-TDS 2.2.6.6).
const SP_PREPARE: u16 = 11;
/// `sp_execute`'s `ProcID` (MS-TDS 2.2.6.6).
pub const SP_EXECUTE: u16 = 12;
/// `sp_prepexec`'s `ProcID`.
pub const SP_PREPEXEC: u16 = 13;
/// `sp_prepexecrpc`'s `ProcID`.
const SP_PREPEXECRPC: u16 = 14;
/// `sp_unprepare`'s `ProcID`.
pub const SP_UNPREPARE: u16 = 15;

/// Zero-length `NULLTYPE` (MS-TDS 2.2.5.4.1).
const NULLTYPE: u8 = 0x1F;
/// Fixed 1-byte integer `INT1TYPE` (MS-TDS 2.2.5.4.1).
const INT1: u8 = 0x30;
/// Fixed 1-byte boolean `BITTYPE` (MS-TDS 2.2.5.4.1).
const BIT: u8 = 0x32;
/// Fixed 2-byte integer `INT2TYPE` (MS-TDS 2.2.5.4.1).
const INT2: u8 = 0x34;
/// Fixed 4-byte integer `INT4TYPE` (MS-TDS 2.2.5.4.1).
const INT4: u8 = 0x38;
/// Fixed 4-byte `DATETIM4TYPE` (MS-TDS 2.2.5.4.1).
const DATETIM4: u8 = 0x3A;
/// Fixed 4-byte `FLT4TYPE` (MS-TDS 2.2.5.4.1).
const FLT4: u8 = 0x3B;
/// Fixed 8-byte `MONEYTYPE` (MS-TDS 2.2.5.4.1).
const MONEY: u8 = 0x3C;
/// Fixed 8-byte `DATETIMETYPE` (MS-TDS 2.2.5.4.1).
const DATETIME: u8 = 0x3D;
/// Fixed 8-byte `FLT8TYPE` (MS-TDS 2.2.5.4.1).
const FLT8: u8 = 0x3E;
/// Fixed 4-byte `MONEY4TYPE` (MS-TDS 2.2.5.4.1).
const MONEY4: u8 = 0x7A;
/// Fixed 8-byte `INT8TYPE` (MS-TDS 2.2.5.4.1).
const INT8: u8 = 0x7F;
/// Nullable 16-byte `GUIDTYPE` (MS-TDS 2.2.5.4.3).
const GUID: u8 = 0x24;
/// Nullable 3-byte `DATENTYPE` (MS-TDS 2.2.5.4.3).
const DATEN: u8 = 0x28;
/// Nullable `TIMENTYPE` (MS-TDS 2.2.5.4.3).
const TIMEN: u8 = 0x29;
/// Nullable `DATETIME2NTYPE` (MS-TDS 2.2.5.4.3).
const DATETIME2N: u8 = 0x2A;
/// Nullable `DATETIMEOFFSETNTYPE` (MS-TDS 2.2.5.4.3).
const DATETIMEOFFSETN: u8 = 0x2B;
/// Nullable 1-byte `BITNTYPE` (MS-TDS 2.2.5.4.3).
const BITN: u8 = 0x68;
/// Nullable `DECIMALNTYPE` (MS-TDS 2.2.5.4.3).
const DECIMALN: u8 = 0x6A;
/// Nullable `NUMERICNTYPE` (MS-TDS 2.2.5.4.3).
const NUMERICN: u8 = 0x6C;
/// Nullable `FLTNTYPE` (MS-TDS 2.2.5.4.3).
const FLTN: u8 = 0x6D;
/// Nullable `MONEYNTYPE` (MS-TDS 2.2.5.4.3).
const MONEYN: u8 = 0x6E;
/// Nullable `DATETIMNTYPE` (MS-TDS 2.2.5.4.3).
const DATETIMN: u8 = 0x6F;
/// Legacy binary LOB `IMAGETYPE` (MS-TDS 2.2.5.4.2).
const IMAGE: u8 = 0x22;
/// Legacy text LOB `TEXTTYPE` (MS-TDS 2.2.5.4.2).
const TEXT: u8 = 0x23;
/// `SSVARIANTTYPE` (MS-TDS 2.2.5.4.2).
const SSVARIANT: u8 = 0x62;
/// Legacy Unicode LOB `NTEXTTYPE` (MS-TDS 2.2.5.4.2).
const NTEXT: u8 = 0x63;
/// Variable-length or PLP binary `BIGVARBINARYTYPE` (MS-TDS 2.2.5.4.2, 2.2.5.4.4).
const BIGVARBINARY: u8 = 0xA5;
/// Variable-length or PLP string `BIGVARCHARTYPE` (MS-TDS 2.2.5.4.2, 2.2.5.4.4).
const BIGVARCHAR: u8 = 0xA7;
/// Fixed-width binary `BIGBINARYTYPE` (MS-TDS 2.2.5.4.2).
const BIGBINARY: u8 = 0xAD;
/// Fixed-width string `BIGCHARTYPE` (MS-TDS 2.2.5.4.2).
const BIGCHAR: u8 = 0xAF;
/// Variable-length or PLP Unicode string `NVARCHARTYPE` (MS-TDS 2.2.5.4.2, 2.2.5.4.4).
const NVARCHAR: u8 = 0xE7;
/// Fixed-width Unicode string `NCHARTYPE` (MS-TDS 2.2.5.4.2).
const NCHAR: u8 = 0xEF;
/// CLR user-defined type `UDTTYPE` (MS-TDS 2.2.5.5.2).
const UDT: u8 = 0xF0;
/// PLP `XMLTYPE` (MS-TDS 2.2.5.4.4).
const XML: u8 = 0xF1;
/// Table-valued parameter `TVPTYPE` (MS-TDS 2.2.5.5.5).
const TVP: u8 = 0xF3;
/// PLP `JSONTYPE` (MS-TDS 2.2.5.4.4).
const JSON: u8 = 0xF4;
/// USHORT-length `VECTORTYPE` (MS-TDS 2.2.5.4.2).
const VECTOR: u8 = 0xF5;
/// `fByRefValue` bit of `ParameterData`'s `StatusFlags` (MS-TDS 2.2.6.6).
const BY_REF_VALUE_FLAG: u8 = 0x01;
/// `fDefaultValue` bit of `ParameterData`'s `StatusFlags` (MS-TDS 2.2.6.6).
const DEFAULT_VALUE_FLAG: u8 = 0x02;
/// `fEncrypted` bit of `ParameterData`'s `StatusFlags` (MS-TDS 2.2.6.6).
const ENCRYPTED_FLAG: u8 = 0x08;
/// `MS-TDS 2.2.6.6`: `ProcName` length MUST be at most 1,046 bytes (523 UTF-16 code units).
const MAX_PROC_NAME_UTF16_UNITS: u16 = 523;
/// `MS-TDS 2.2.6.6`: TDS 7.2+ `BatchFlag` separating RPC requests in a batch.
const RPC_BATCH_FLAG: u8 = 0xFF;
/// `MS-TDS 2.2.6.6`: TDS 7.2+ `NoExecFlag` suppressing the preceding RPC.
const RPC_NO_EXEC_FLAG: u8 = 0xFE;
/// `PLP_NULL` sentinel (MS-TDS 2.2.5.2.3).
const PLP_NULL: u64 = u64::MAX;
/// `UNKNOWN_PLP_LEN` sentinel (MS-TDS 2.2.5.2.3).
const PLP_UNKNOWN_LEN: u64 = u64::MAX - 1;
/// Maximum byte length of legacy LOBs (`TEXT`/`NTEXT`/`IMAGE`, MS-TDS 2.2.5.4.2: 0 to 2 GB).
const MAX_LONG_LOB_BYTES: u32 = i32::MAX as u32;

/// A system stored procedure an RPC request calls — either via `ProcID`
/// shortcut or by a recognized MS-TDS 2.2.6.6 procedure name normalized to its
/// `ProcID` — together with its first parameter's value when that is a non-NULL
/// INT (the handle `sp_execute` and `sp_unprepare` take).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcProcCall {
    pub proc_id: u16,
    pub first_int: Option<i32>,
}

enum RpcTarget<'a> {
    ProcId {
        proc_id: u16,
        params: &'a [u8],
    },
    Named {
        name: String,
        name_bytes: &'a [u8],
        params: &'a [u8],
    },
}

impl<'a> RpcTarget<'a> {
    fn params(&self) -> &'a [u8] {
        match self {
            Self::ProcId { params, .. } | Self::Named { params, .. } => params,
        }
    }
}

enum RpcParamValue {
    Int32(i32),
    Text(String),
    Other,
}

struct ParsedParam<'a> {
    value: RpcParamValue,
    output_name: Option<&'a [u8]>,
    is_default: bool,
    unsupported: Option<String>,
    raw: &'a [u8],
    rest: &'a [u8],
}

struct ParsedRpcParams<'a> {
    count: usize,
    first_int: Option<i32>,
    first_output_name: Option<&'a [u8]>,
    statement: Option<String>,
    non_default_params: Vec<&'a [u8]>,
    invalid_prepare_option: bool,
    no_exec: bool,
}

fn rpc_error(msg: impl Into<String>) -> ProtocolError {
    ProtocolError::Protocol(msg.into())
}

fn decode_utf16le(bytes: &[u8]) -> Result<String, ProtocolError> {
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(rpc_error(format!(
            "Odd UTF-16LE byte length: {}",
            bytes.len()
        )));
    }
    char::decode_utf16(chunks.iter().map(|chunk| u16::from_le_bytes(*chunk)))
        .collect::<Result<String, _>>()
        .map_err(|e| rpc_error(format!("Invalid UTF-16LE sequence: {e}")))
}

/// Maps a special system stored procedure name (`MS-TDS 2.2.6.6`, optionally
/// `sys.`- or `dbo.`-qualified and bracket-delimited) to its `ProcID`,
/// case-insensitively.
fn system_proc_id(name: &str) -> Option<u16> {
    fn unbracket(ident: &str) -> &str {
        ident
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(ident)
    }

    let bare = match name.split_once('.') {
        None => unbracket(name),
        Some((schema, proc_name))
            if unbracket(schema).eq_ignore_ascii_case("sys")
                || unbracket(schema).eq_ignore_ascii_case("dbo") =>
        {
            unbracket(proc_name)
        }
        Some(_) => return None,
    };
    match bare.to_ascii_lowercase().as_str() {
        "sp_cursor" => Some(SP_CURSOR),
        "sp_cursoropen" => Some(SP_CURSOROPEN),
        "sp_cursorprepare" => Some(SP_CURSORPREPARE),
        "sp_cursorexecute" => Some(SP_CURSOREXECUTE),
        "sp_cursorprepexec" => Some(SP_CURSORPREPEXEC),
        "sp_cursorunprepare" => Some(SP_CURSORUNPREPARE),
        "sp_cursorfetch" => Some(SP_CURSORFETCH),
        "sp_cursoroption" => Some(SP_CURSOROPTION),
        "sp_cursorclose" => Some(SP_CURSORCLOSE),
        "sp_executesql" => Some(SP_EXECUTESQL),
        "sp_prepare" => Some(SP_PREPARE),
        "sp_execute" => Some(SP_EXECUTE),
        "sp_prepexec" => Some(SP_PREPEXEC),
        "sp_prepexecrpc" => Some(SP_PREPEXECRPC),
        "sp_unprepare" => Some(SP_UNPREPARE),
        _ => None,
    }
}

/// Parses `NameLenProcID` and `OptionFlags` of one `RPCReqBatch`
/// (`MS-TDS 2.2.6.6`), normalizing recognized system stored procedure names to
/// `RpcTarget::ProcId`.
fn parse_rpc_call_after_headers(after_headers: &[u8]) -> Result<RpcTarget<'_>, ProtocolError> {
    let name_len_bytes: [u8; 2] = after_headers
        .get(..2)
        .ok_or_else(|| rpc_error("Truncated RPC NameLenProcID"))?
        .try_into()
        .unwrap();
    let name_len = u16::from_le_bytes(name_len_bytes);
    if name_len == 0xFFFF {
        let [id_lo, id_hi, _, _, params @ ..] = after_headers
            .get(2..)
            .ok_or_else(|| rpc_error("Truncated RPC ProcID"))?
        else {
            return Err(rpc_error("Truncated RPC ProcID or OptionFlags"));
        };
        let proc_id = u16::from_le_bytes([*id_lo, *id_hi]);
        if !(SP_CURSOR..=SP_UNPREPARE).contains(&proc_id) {
            return Err(rpc_error(format!("Undefined RPC ProcID: {proc_id}")));
        }
        Ok(RpcTarget::ProcId { proc_id, params })
    } else {
        if name_len > MAX_PROC_NAME_UTF16_UNITS {
            return Err(rpc_error(format!(
                "RPC ProcName length {name_len} UTF-16 units exceeds maximum {MAX_PROC_NAME_UTF16_UNITS}"
            )));
        }
        let name_bytes_len = usize::from(name_len) * 2;
        let name_bytes = after_headers
            .get(2..2 + name_bytes_len)
            .ok_or_else(|| rpc_error("Truncated RPC ProcName"))?;
        let name = decode_utf16le(name_bytes)?;
        let params = after_headers
            .get(2 + name_bytes_len + 2..)
            .ok_or_else(|| rpc_error("Truncated RPC OptionFlags"))?;
        if let Some(proc_id) = system_proc_id(&name) {
            Ok(RpcTarget::ProcId { proc_id, params })
        } else {
            Ok(RpcTarget::Named {
                name,
                name_bytes,
                params,
            })
        }
    }
}

/// Parses and validates `ALL_HEADERS` (MS-TDS 2.2.5.3), `NameLenProcID`, and
/// `OptionFlags` of an `RPCRequest` (MS-TDS 2.2.6.6). Recognized system stored
/// procedure names normalize to `RpcTarget::ProcId` while preserving the
/// remaining `ParameterData` bytes.
fn parse_rpc_target(body: &[u8]) -> Result<RpcTarget<'_>, ProtocolError> {
    // Validate ALL_HEADERS TotalLength, enclosed header types/lengths/bounds,
    // duplicate counts, and required TransactionDescriptor (MS-TDS 2.2.5.3).
    let header_check = check_request_body(PacketType::RpcRequest, body, 0x7400_0004);
    if let Some(breach) = header_check.breaches.into_iter().next() {
        return Err(rpc_error(format!("Invalid RPC ALL_HEADERS: {breach}")));
    }
    let headers_len_bytes: [u8; 4] = body[..4].try_into().unwrap();
    let headers_len = usize::try_from(u32::from_le_bytes(headers_len_bytes))
        .map_err(|_| rpc_error("RPC ALL_HEADERS length overflows usize"))?;
    parse_rpc_call_after_headers(&body[headers_len..])
}

/// Positional index of `@stmt` for each implemented statement-carrying system
/// `ProcID` (MS-TDS 2.2.6.6).
fn statement_param_index(proc_id: u16) -> Option<usize> {
    match proc_id {
        SP_EXECUTESQL => Some(0),
        SP_PREPARE | SP_PREPEXEC => Some(2),
        _ => None,
    }
}

fn read_ushort_bytes(max_len: u16, data: &[u8]) -> Result<(Option<&[u8]>, &[u8]), ProtocolError> {
    if max_len > MAX_BOUNDED_STRING_BYTES {
        return Err(rpc_error(format!(
            "Invalid bounded variable-length max length: {max_len}"
        )));
    }
    let len_bytes: [u8; 2] = data
        .get(..2)
        .ok_or_else(|| rpc_error("Truncated USHORT parameter length"))?
        .try_into()
        .unwrap();
    let len = u16::from_le_bytes(len_bytes);
    let rest = &data[2..];
    if len == u16::MAX {
        return Ok((None, rest));
    }
    if len > max_len {
        return Err(rpc_error(format!(
            "USHORT parameter length {len} exceeds max length {max_len}"
        )));
    }
    let len = usize::from(len);
    let bytes = rest
        .get(..len)
        .ok_or_else(|| rpc_error("Truncated USHORT parameter value"))?;
    Ok((Some(bytes), &rest[len..]))
}

fn validate_utf16le_alignment(byte_len: usize) -> Result<(), ProtocolError> {
    if !byte_len.is_multiple_of(2) {
        return Err(rpc_error(format!("Odd UTF-16LE byte length: {byte_len}")));
    }
    Ok(())
}

fn read_ushort_utf16(
    max_len: u16,
    data: &[u8],
    decode_text: bool,
) -> Result<(RpcParamValue, &[u8]), ProtocolError> {
    // MS-TDS 2.2.5.4.2: bounded NCHAR/NVARCHAR max_len is at most 8,000 bytes
    // (4,000 UTF-16 code units, so always even).
    if max_len > MAX_BOUNDED_STRING_BYTES || !max_len.is_multiple_of(2) {
        return Err(rpc_error(format!(
            "Invalid bounded Unicode string max length: {max_len}"
        )));
    }
    let (bytes, rest) = read_ushort_bytes(max_len, data)?;
    match bytes {
        None => Ok((RpcParamValue::Other, rest)),
        Some(bytes) => {
            validate_utf16le_alignment(bytes.len())?;
            let value = if decode_text {
                RpcParamValue::Text(decode_utf16le(bytes)?)
            } else {
                RpcParamValue::Other
            };
            Ok((value, rest))
        }
    }
}

struct PlpPayload {
    byte_len: usize,
    bytes: Vec<u8>,
}

fn read_plp(data: &[u8], collect: bool) -> Result<(Option<PlpPayload>, &[u8]), ProtocolError> {
    let total_len_bytes: [u8; 8] = data
        .get(..8)
        .ok_or_else(|| rpc_error("Truncated PLP total length"))?
        .try_into()
        .unwrap();
    let total_len = u64::from_le_bytes(total_len_bytes);
    let mut rest = &data[8..];
    if total_len == PLP_NULL {
        return Ok((None, rest));
    }
    let mut bytes = Vec::new();
    let mut seen_bytes = 0usize;
    loop {
        let chunk_len_bytes: [u8; 4] = rest
            .get(..4)
            .ok_or_else(|| rpc_error("Truncated PLP chunk length"))?
            .try_into()
            .unwrap();
        let chunk_len = usize::try_from(u32::from_le_bytes(chunk_len_bytes))
            .map_err(|_| rpc_error("PLP chunk length overflows usize"))?;
        rest = &rest[4..];
        if chunk_len == 0 {
            break;
        }
        let chunk = rest
            .get(..chunk_len)
            .ok_or_else(|| rpc_error("Truncated PLP chunk payload"))?;
        seen_bytes = seen_bytes
            .checked_add(chunk_len)
            .ok_or_else(|| rpc_error("PLP payload length overflows usize"))?;
        if collect {
            bytes.extend_from_slice(chunk);
        }
        rest = &rest[chunk_len..];
    }
    if total_len != PLP_UNKNOWN_LEN && total_len != seen_bytes as u64 {
        return Err(rpc_error(format!(
            "PLP total length {total_len} does not match payload bytes {seen_bytes}"
        )));
    }
    Ok((
        Some(PlpPayload {
            byte_len: seen_bytes,
            bytes,
        }),
        rest,
    ))
}

fn skip_plp_bytes(data: &[u8]) -> Result<&[u8], ProtocolError> {
    let (_, rest) = read_plp(data, false)?;
    Ok(rest)
}

fn read_plp_utf16(data: &[u8], decode_text: bool) -> Result<(RpcParamValue, &[u8]), ProtocolError> {
    let (payload, rest) = read_plp(data, decode_text)?;
    match payload {
        None => Ok((RpcParamValue::Other, rest)),
        Some(PlpPayload { byte_len, bytes }) => {
            validate_utf16le_alignment(byte_len)?;
            let value = if decode_text {
                RpcParamValue::Text(decode_utf16le(&bytes)?)
            } else {
                RpcParamValue::Other
            };
            Ok((value, rest))
        }
    }
}

fn read_b_varchar(data: &[u8]) -> Result<&[u8], ProtocolError> {
    let (&char_len, rest) = data
        .split_first()
        .ok_or_else(|| rpc_error("Truncated B_VARCHAR length"))?;
    let byte_len = usize::from(char_len) * 2;
    rest.get(byte_len..)
        .ok_or_else(|| rpc_error("Truncated B_VARCHAR payload"))
}

fn read_non_empty_b_varchar<'a>(data: &'a [u8], field: &str) -> Result<&'a [u8], ProtocolError> {
    let (&char_len, _) = data
        .split_first()
        .ok_or_else(|| rpc_error(format!("Truncated {field} B_VARCHAR length")))?;
    if char_len == 0 {
        return Err(rpc_error(format!("{field} must not be empty")));
    }
    read_b_varchar(data)
}

fn read_empty_b_varchar<'a>(data: &'a [u8], field: &str) -> Result<&'a [u8], ProtocolError> {
    let (&char_len, rest) = data
        .split_first()
        .ok_or_else(|| rpc_error(format!("Truncated {field} B_VARCHAR length")))?;
    if char_len != 0 {
        return Err(rpc_error(format!(
            "{field} must be zero-length, got {char_len} UTF-16 units (MS-TDS 2.2.5.5.5.1)"
        )));
    }
    Ok(rest)
}

fn read_bounded_b_varchar<'a>(
    data: &'a [u8],
    max_chars: u8,
    field: &str,
) -> Result<&'a [u8], ProtocolError> {
    let (&char_len, _) = data
        .split_first()
        .ok_or_else(|| rpc_error(format!("Truncated {field} B_VARCHAR length")))?;
    if char_len > max_chars {
        return Err(rpc_error(format!(
            "{field} length {char_len} exceeds maximum {max_chars} UTF-16 units (MS-TDS 2.2.5.5.5.1)"
        )));
    }
    read_b_varchar(data)
}

fn read_us_varchar(data: &[u8]) -> Result<&[u8], ProtocolError> {
    let len_bytes: [u8; 2] = data
        .get(..2)
        .ok_or_else(|| rpc_error("Truncated US_VARCHAR length"))?
        .try_into()
        .unwrap();
    let byte_len = usize::from(u16::from_le_bytes(len_bytes)) * 2;
    data[2..]
        .get(byte_len..)
        .ok_or_else(|| rpc_error("Truncated US_VARCHAR payload"))
}

fn parse_long_lob_meta(
    after_type: &[u8],
    collation_bytes: usize,
) -> Result<(u32, &[u8]), ProtocolError> {
    let max_len_bytes: [u8; 4] = after_type
        .get(..4)
        .ok_or_else(|| rpc_error("Truncated legacy LOB max length"))?
        .try_into()
        .unwrap();
    let max_len = u32::from_le_bytes(max_len_bytes);
    if max_len > MAX_LONG_LOB_BYTES {
        return Err(rpc_error(format!(
            "Invalid legacy LOB max length: {max_len}"
        )));
    }
    let rest = after_type
        .get(4 + collation_bytes..)
        .ok_or_else(|| rpc_error("Truncated legacy LOB header"))?;
    Ok((max_len, rest))
}

fn read_long_lob_value(max_len: u32, data: &[u8]) -> Result<(Option<&[u8]>, &[u8]), ProtocolError> {
    let len_bytes: [u8; 4] = data
        .get(..4)
        .ok_or_else(|| rpc_error("Truncated legacy LOB value length"))?
        .try_into()
        .unwrap();
    let len = u32::from_le_bytes(len_bytes);
    let rest = &data[4..];
    if len == u32::MAX {
        return Ok((None, rest));
    }
    if len > max_len {
        return Err(rpc_error(format!(
            "Legacy LOB length {len} exceeds max length {max_len}"
        )));
    }
    let len = usize::try_from(len).map_err(|_| rpc_error("Legacy LOB length overflows usize"))?;
    let bytes = rest
        .get(..len)
        .ok_or_else(|| rpc_error("Truncated legacy LOB payload"))?;
    Ok((Some(bytes), &rest[len..]))
}

fn read_long_lob(
    after_type: &[u8],
    collation_bytes: usize,
) -> Result<(Option<&[u8]>, &[u8]), ProtocolError> {
    let (max_len, data) = parse_long_lob_meta(after_type, collation_bytes)?;
    read_long_lob_value(max_len, data)
}

/// Parsed `TYPE_INFO` (`MS-TDS 2.2.5.4`) shared between RPC parameters
/// (`MS-TDS 2.2.6.6`), TVP columns (`MS-TDS 2.2.5.5.5.1`), and `BulkLoadBCP`
/// columns (`MS-TDS 2.2.6.1`).
#[derive(Clone, Copy)]
enum TdsTypeSpec {
    Fixed(usize),
    Bit,
    BitN,
    Int4,
    IntN4,
    ByteLenExact(u8),
    Temporal { kind: Temporal, nullable: bool },
    DecimalN { max_len: u8, precision: u8 },
    UShort { max_len: u16, unicode: bool },
    Plp { unicode: bool },
    LongLob { max_len: u32, unicode: bool },
    UnsupportedSsVariant(u32),
    UnsupportedVector { max_len: u16, scale: u8 },
    UnsupportedBcpLob { type_id: u8, max_len: u32 },
}

impl TdsTypeSpec {
    fn unsupported_type_id(self) -> Option<u8> {
        match self {
            Self::UnsupportedSsVariant(_) => Some(SSVARIANT),
            Self::UnsupportedVector { .. } => Some(VECTOR),
            Self::UnsupportedBcpLob { type_id, .. } => Some(type_id),
            _ => None,
        }
    }
}

/// SQL Server accepts zero padding beyond the precision's nominal width
/// (MS-TDS 2.2.5.5.1.6; see docs/protocols/spec-ambiguities.md).
fn valid_decimal_value(precision: u8, value: &[u8]) -> bool {
    let [0 | 1, magnitude @ ..] = value else {
        return false;
    };
    if !matches!(magnitude.len(), 4 | 8 | 12 | 16) {
        return false;
    }
    let mut bytes = [0; 16];
    bytes[..magnitude.len()].copy_from_slice(magnitude);
    u128::from_le_bytes(bytes) < 10u128.pow(u32::from(precision))
}

/// Days from 0001-01-01 to 9999-12-31.
const MAX_DATE_DAYS: u64 = 3_652_058;

/// A date or time type of `MS-TDS 2.2.5.5.1.8`; the `u8` is the scale.
#[derive(Clone, Copy)]
enum Temporal {
    Date,
    Time(u8),
    DateTime2(u8),
    DateTimeOffset(u8),
    DateTime,
    SmallDateTime,
}

/// Bytes of a `time(scale)` value (MS-TDS 2.2.5.5.1.8).
fn time_len(scale: u8) -> Option<usize> {
    match scale {
        0..=2 => Some(3),
        3..=4 => Some(4),
        5..=7 => Some(5),
        _ => None,
    }
}

fn le_uint(bytes: &[u8]) -> u64 {
    bytes.iter().rev().fold(0, |n, &b| n << 8 | u64::from(b))
}

impl Temporal {
    fn len(self) -> usize {
        match self {
            Self::Date => 3,
            Self::Time(s) => time_len(s).unwrap_or(0),
            Self::DateTime2(s) => 3 + time_len(s).unwrap_or(0),
            Self::DateTimeOffset(s) => 5 + time_len(s).unwrap_or(0),
            Self::DateTime => 8,
            Self::SmallDateTime => 4,
        }
    }

    /// Whether a value of exactly `self.len()` bytes is a date and time SQL
    /// Server 2025 accepts: 0001-01-01 to 9999-12-31, a time below one day,
    /// and a `DATETIMEOFFSET` offset of -840 to 840 minutes (MS-TDS 2.2.5.5.1.8)
    /// whose local time stays in that range. `DATETIME` spans 1753-01-01 to
    /// 9999-12-31 at 300 counts per second; `SMALLDATETIME` days are unbounded
    /// but its minutes stay below one day. See docs/protocols/spec-ambiguities.md.
    fn valid(self, value: &[u8]) -> bool {
        let units_per_day = |scale: u8| 86_400 * 10u64.pow(u32::from(scale));
        let date_time = |scale: u8, v: &[u8]| {
            let (time, date) = v.split_at(v.len() - 3);
            let (time, date) = (le_uint(time), le_uint(date));
            (time < units_per_day(scale) && date <= MAX_DATE_DAYS)
                .then(|| i128::from(date * units_per_day(scale) + time))
        };
        match self {
            Self::Date => le_uint(value) <= MAX_DATE_DAYS,
            Self::Time(s) => le_uint(value) < units_per_day(s),
            Self::DateTime2(s) => date_time(s, value).is_some(),
            Self::DateTimeOffset(s) => {
                let (utc, offset) = value.split_at(value.len() - 2);
                let offset = i16::from_le_bytes([offset[0], offset[1]]);
                let minute = i128::from(60 * 10u64.pow(u32::from(s)));
                let days = i128::from(MAX_DATE_DAYS + 1) * i128::from(units_per_day(s));
                (-840..=840).contains(&offset)
                    && date_time(s, utc)
                        .is_some_and(|utc| (0..days).contains(&(utc + i128::from(offset) * minute)))
            }
            Self::DateTime => {
                let days = i32::from_le_bytes([value[0], value[1], value[2], value[3]]);
                (-53_690..=2_958_463).contains(&days) && le_uint(&value[4..]) < 25_920_000
            }
            Self::SmallDateTime => le_uint(&value[2..]) < 1_440,
        }
    }
}

/// Validates a `SQL_VARIANT` value payload (`MS-TDS 2.2.5.4.2` / `2.2.5.5.4`):
/// 4-byte total length (`0` = NULL; otherwise `2..=max_len` bytes starting with
/// `base_type`, `prop_len`, base-type properties, and exact permitted base-type
/// value bytes).
fn skip_ssvariant_value(max_len: u32, data: &[u8]) -> Result<&[u8], ProtocolError> {
    let &[b0, b1, b2, b3, ref rest @ ..] = data else {
        return Err(rpc_error("Truncated SQL_VARIANT length"));
    };
    let total_len = u32::from_le_bytes([b0, b1, b2, b3]);
    if total_len == 0 {
        return Ok(rest);
    }
    if total_len < 2 || total_len > max_len {
        return Err(rpc_error(format!(
            "Invalid SQL_VARIANT total length {total_len} for max length {max_len}"
        )));
    }
    let len =
        usize::try_from(total_len).map_err(|_| rpc_error("SQL_VARIANT length overflows usize"))?;
    let payload = rest
        .get(..len)
        .ok_or_else(|| rpc_error("Truncated SQL_VARIANT value"))?;
    let base_type = payload[0];
    let prop_len = usize::from(payload[1]);
    if 2 + prop_len > len {
        return Err(rpc_error(format!(
            "SQL_VARIANT property length {prop_len} exceeds total length {len}"
        )));
    }
    let props = &payload[2..2 + prop_len];
    let val_bytes = &payload[2 + prop_len..];
    let data_len = val_bytes.len();

    let valid = match base_type {
        INT1 => prop_len == 0 && data_len == 1,
        BIT => prop_len == 0 && data_len == 1 && matches!(val_bytes[0], 0x00 | 0x01),
        INT2 => prop_len == 0 && data_len == 2,
        INT4 | FLT4 | MONEY4 => prop_len == 0 && data_len == 4,
        MONEY | FLT8 | INT8 => prop_len == 0 && data_len == 8,
        GUID => prop_len == 0 && data_len == 16,
        DATEN | DATETIME | DATETIM4 | TIMEN | DATETIME2N | DATETIMEOFFSETN => {
            let kind = match (base_type, props) {
                (DATEN, []) => Some(Temporal::Date),
                (DATETIME, []) => Some(Temporal::DateTime),
                (DATETIM4, []) => Some(Temporal::SmallDateTime),
                (TIMEN, &[s]) if time_len(s).is_some() => Some(Temporal::Time(s)),
                (DATETIME2N, &[s]) if time_len(s).is_some() => Some(Temporal::DateTime2(s)),
                (DATETIMEOFFSETN, &[s]) if time_len(s).is_some() => {
                    Some(Temporal::DateTimeOffset(s))
                }
                _ => None,
            };
            kind.is_some_and(|kind| data_len == kind.len() && kind.valid(val_bytes))
        }
        DECIMALN | NUMERICN => {
            prop_len == 2
                && (1..=38).contains(&props[0])
                && props[1] <= props[0]
                && valid_decimal_value(props[0], val_bytes)
        }
        BIGVARBINARY | BIGBINARY => {
            if prop_len != 2 {
                false
            } else {
                let max_bytes = u16::from_le_bytes([props[0], props[1]]);
                let fixed = base_type == BIGBINARY;
                max_bytes <= MAX_BOUNDED_STRING_BYTES
                    && if fixed {
                        max_bytes > 0 && data_len == usize::from(max_bytes)
                    } else {
                        data_len <= usize::from(max_bytes)
                    }
            }
        }
        BIGVARCHAR | BIGCHAR | NVARCHAR | NCHAR => {
            if prop_len != 7 {
                false
            } else {
                let unicode = matches!(base_type, NVARCHAR | NCHAR);
                let fixed = matches!(base_type, BIGCHAR | NCHAR);
                let max_bytes = u16::from_le_bytes([props[5], props[6]]);
                max_bytes <= MAX_BOUNDED_STRING_BYTES
                    && (!unicode || (max_bytes.is_multiple_of(2) && data_len.is_multiple_of(2)))
                    && if fixed {
                        max_bytes > 0 && data_len == usize::from(max_bytes)
                    } else {
                        data_len <= usize::from(max_bytes)
                    }
            }
        }
        _ => false,
    };
    if !valid {
        return Err(rpc_error(format!(
            "Invalid SQL_VARIANT payload: base_type=0x{base_type:02x}, prop_len={prop_len}, \
             data_len={data_len} (MS-TDS 2.2.5.5.4)"
        )));
    }
    Ok(&rest[len..])
}

/// Validates a `VECTORTYPE` value payload (`MS-TDS 2.2.5.5.7`): `USHORTLEN`
/// (`0xFFFF` = NULL; otherwise `max_len` bytes starting with the 8-byte header
/// `[0xA9, 0x01, dims_lo, dims_hi, base_type, 0, 0, 0]` matching metadata
/// `scale` and exact element byte count `8 + dims * element_size`).
fn skip_vector_value(max_len: u16, scale: u8, data: &[u8]) -> Result<&[u8], ProtocolError> {
    const VECTOR_LAYOUT_FORMAT_V1: u8 = 0xA9;
    const VECTOR_LAYOUT_VERSION_V1: u8 = 0x01;
    const VECTOR_HEADER_SIZE: usize = 8;

    let (bytes, rest) = read_ushort_bytes(max_len, data)?;
    if let Some(bytes) = bytes {
        if bytes.len() < VECTOR_HEADER_SIZE {
            return Err(rpc_error(format!(
                "Invalid VECTOR value length {} (shorter than 8-byte header, MS-TDS 2.2.5.5.7)",
                bytes.len()
            )));
        }
        let layout_format = bytes[0];
        let layout_version = bytes[1];
        let dims = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
        let base_type = bytes[4];
        let reserved = &bytes[5..8];
        let element_size = if scale == 0 { 4usize } else { 2usize };
        let expected_len = VECTOR_HEADER_SIZE + dims * element_size;
        if layout_format != VECTOR_LAYOUT_FORMAT_V1
            || layout_version != VECTOR_LAYOUT_VERSION_V1
            || dims == 0
            || base_type != scale
            || reserved != [0, 0, 0]
            || bytes.len() != expected_len
            || bytes.len() != usize::from(max_len)
        {
            return Err(rpc_error(format!(
                "Invalid VECTOR header/payload: format=0x{layout_format:02x}, \
                 version=0x{layout_version:02x}, dims={dims}, base_type=0x{base_type:02x} \
                 (expected 0x{scale:02x}), len={} (expected {expected_len}, max_len={max_len}) \
                 (MS-TDS 2.2.5.5.7)",
                bytes.len()
            )));
        }
    }
    Ok(rest)
}

/// Validates an `IMAGE`/`TEXT`/`NTEXT` row value in `BulkLoadBCP`
/// (`MS-TDS 2.2.5.4.2` / `2.2.6.1`): 1-byte `TEXTPTR` length (`0` = NULL;
/// otherwise `textptr` + 8-byte timestamp + `u32` data length + payload).
fn skip_bcp_lob_value(type_id: u8, max_len: u32, data: &[u8]) -> Result<&[u8], ProtocolError> {
    let (&textptr_len, rest) = data
        .split_first()
        .ok_or_else(|| rpc_error("Truncated BulkLoad LOB textptr length"))?;
    if textptr_len == 0 {
        return Ok(rest);
    }
    let after_ptr = rest
        .get(usize::from(textptr_len) + 8..)
        .ok_or_else(|| rpc_error("Truncated BulkLoad LOB textptr or timestamp"))?;
    let &[b0, b1, b2, b3, ref val @ ..] = after_ptr else {
        return Err(rpc_error("Truncated BulkLoad LOB data length"));
    };
    let data_len = u32::from_le_bytes([b0, b1, b2, b3]);
    if data_len > max_len {
        return Err(rpc_error(format!(
            "BulkLoad LOB length {data_len} exceeds max length {max_len}"
        )));
    }
    if type_id == NTEXT && !data_len.is_multiple_of(2) {
        return Err(rpc_error(format!(
            "BulkLoad NTEXT byte length {data_len} must be even (UTF-16LE)"
        )));
    }
    let len =
        usize::try_from(data_len).map_err(|_| rpc_error("BulkLoad LOB length overflows usize"))?;
    val.get(len..)
        .ok_or_else(|| rpc_error("Truncated BulkLoad LOB payload"))
}

/// Validates a CLR `UDTTYPE` (`0xF0`) RPC parameter's `UDT_INFO` (three
/// `B_VARCHAR` name parts with a non-empty type name) and `PLP` value
/// (`MS-TDS 2.2.5.5.2`).
fn skip_udt_rpc_param(rest: &[u8]) -> Result<&[u8], ProtocolError> {
    let rest = read_b_varchar(rest)?;
    let rest = read_b_varchar(rest)?;
    let rest = read_non_empty_b_varchar(rest, "UDT type_name")?;
    skip_plp_bytes(rest)
}

/// Validates a `TVPTYPE` (`0xF3`) RPC parameter's three-part name (all three
/// parts may be empty when stored-procedure metadata supplies the table type),
/// column metadata (`TVP_NOMETADATA` `0xFFFF` for NULL TVPs or `1..=1024`
/// columns with `fDefault` `0x0200` column flags), optional metadata tokens
/// (`TVP_ORDER_UNIQUE` `0x10`, `TVP_COLUMN_ORDERING` `0x11`, terminated by
/// `0x00`), and `TVP_ROW` (`0x01`) rows terminated by `0x00`
/// (`MS-TDS 2.2.5.5.5` / `2.2.5.5.5.2`).
fn skip_tvp_rpc_param(rest: &[u8]) -> Result<&[u8], ProtocolError> {
    const TVP_END_TOKEN: u8 = 0x00;
    const TVP_ROW_TOKEN: u8 = 0x01;
    const TVP_ORDER_UNIQUE_TOKEN: u8 = 0x10;
    const TVP_COLUMN_ORDERING_TOKEN: u8 = 0x11;
    const TVP_NOMETADATA_TOKEN: u16 = 0xFFFF;
    const TVP_FLAG_DEFAULT: u16 = 0x0200;
    const MAX_TVP_COLUMNS: usize = 1024;

    // MS-TDS 2.2.5.5.5.1: DbName MUST be zero-length; OwningSchema and TypeName
    // are limited to 128 Unicode characters and may be empty when stored-procedure
    // metadata supplies the TVP type.
    let rest = read_empty_b_varchar(rest, "TVP DbName")?;
    let rest = read_bounded_b_varchar(rest, 128, "TVP OwningSchema")?;
    let rest = read_bounded_b_varchar(rest, 128, "TVP TypeName")?;
    let &[c0, c1, ref after_count @ ..] = rest else {
        return Err(rpc_error("Truncated TVP column count"));
    };
    let mut rest = after_count;
    let col_count = u16::from_le_bytes([c0, c1]);
    if col_count == TVP_NOMETADATA_TOKEN {
        let &[TVP_END_TOKEN, TVP_END_TOKEN, ref tail @ ..] = rest else {
            return Err(rpc_error(
                "NULL TVP must end with optional-metadata and row-set TVP_END tokens (0x00 0x00)",
            ));
        };
        return Ok(tail);
    }
    let col_count = usize::from(col_count);
    if col_count == 0 || col_count > MAX_TVP_COLUMNS {
        return Err(rpc_error(format!(
            "Invalid TVP column count {col_count} (expected 1..={MAX_TVP_COLUMNS} or 0xFFFF)"
        )));
    }
    let mut cols = Vec::with_capacity(col_count);
    let mut defaulted = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        let head = rest
            .get(..7)
            .ok_or_else(|| rpc_error("Truncated TVP column descriptor"))?;
        // MS-TDS 2.2.5.5.5.1: only fDefault (bit 9, 0x0200) alters TVP_ROW
        // framing; usReserved (bits 10..=15, including 0x0800) and the other
        // non-data flags are ignored on input TVPs.
        let flags = u16::from_le_bytes([head[4], head[5]]);
        let col_type = head[6];
        let (spec, after_type) = match col_type {
            UDT => {
                // MS-TDS 2.2.5.5.2 / 2.2.5.5.5.1: CLR UDT columns in RPC TVPs carry
                // UDT_INFO_IN_RPC (DB_NAME, SCHEMA_NAME, TYPE_NAME as B_VARCHAR; parts
                // may be empty when server TVP metadata supplies the column type) and
                // PLP row cells. Kept out of `parse_type_spec` so BulkLoad still rejects
                // UDT (0xF0) as a protocol violation (MS-TDS 2.2.6.1).
                let after_db = read_b_varchar(&rest[7..])?;
                let after_schema = read_b_varchar(after_db)?;
                let after_name = read_b_varchar(after_schema)?;
                (TdsTypeSpec::Plp { unicode: false }, after_name)
            }
            IMAGE | TEXT | NTEXT => {
                // MS-TDS 2.2.5.5.5.3 does not prohibit IMAGE/TEXT/NTEXT in TVPs;
                // TVP_COLMETADATA uses TYPE_INFO (4-byte max_len <= 2 GB + 5-byte
                // collation for TEXT/NTEXT, no TableName per 2.2.5.5.5.1) and
                // TVP_ROW uses TYPE_VARBYTE (4-byte LONGLEN / 0xFFFFFFFF NULL per
                // 2.2.5.6), distinct from BulkLoadBCP's TableName + TEXTPTR form.
                let collation = if col_type == IMAGE { 0 } else { 5 };
                let (max_len, after_meta) = parse_long_lob_meta(&rest[7..], collation)?;
                (
                    TdsTypeSpec::LongLob {
                        max_len,
                        unicode: col_type == NTEXT,
                    },
                    after_meta,
                )
            }
            // MS-TDS 2.2.5.5.5.3: TVP columns prohibit only the 17 legacy fixed /
            // non-nullable TDS types (requiring their *N / Big* replacements),
            // NULLTYPE (0x1F), and nested TVPTYPE (0xF3).
            INTN | BITN | FLTN | MONEYN | DATETIMN | GUID | DATEN | TIMEN | DATETIME2N
            | DATETIMEOFFSETN | DECIMALN | NUMERICN | BIGVARBINARY | BIGBINARY | BIGVARCHAR
            | BIGCHAR | NVARCHAR | NCHAR | XML | JSON | SSVARIANT | VECTOR => {
                parse_type_spec(col_type, &rest[7..])?
            }
            other => {
                return Err(rpc_error(format!(
                    "TDS type 0x{other:02x} is not allowed as a TVP column (MS-TDS 2.2.5.5.5.3)"
                )));
            }
        };
        // MS-TDS 2.2.5.5.5.1: ColName MUST be a zero-length string in the TVP.
        rest = read_empty_b_varchar(after_type, "TVP ColName")?;
        cols.push(spec);
        defaulted.push(flags & TVP_FLAG_DEFAULT != 0);
    }

    let mut seen_order_unique = false;
    let mut seen_column_ordering = false;
    let mut row_order: Vec<usize> = (0..col_count).collect();
    loop {
        let (&tok, after_tok) = rest
            .split_first()
            .ok_or_else(|| rpc_error("Truncated TVP optional metadata"))?;
        rest = after_tok;
        match tok {
            TVP_END_TOKEN => break,
            TVP_ORDER_UNIQUE_TOKEN => {
                if seen_order_unique {
                    return Err(rpc_error(
                        "Duplicate TVP_ORDER_UNIQUE token (MS-TDS 2.2.5.5.5.2)",
                    ));
                }
                seen_order_unique = true;
                let &[n0, n1, ref after_cnt @ ..] = rest else {
                    return Err(rpc_error("Truncated TVP_ORDER_UNIQUE count"));
                };
                let count = usize::from(u16::from_le_bytes([n0, n1]));
                if count == 0 || count > col_count {
                    return Err(rpc_error(format!(
                        "Invalid TVP_ORDER_UNIQUE count {count} for {col_count} columns"
                    )));
                }
                rest = after_cnt;
                let mut seen_ou = vec![false; col_count];
                for _ in 0..count {
                    let &[o0, o1, order_flags, ref next @ ..] = rest else {
                        return Err(rpc_error("Truncated TVP_ORDER_UNIQUE entry"));
                    };
                    let ord = usize::from(u16::from_le_bytes([o0, o1]));
                    if ord == 0 || ord > col_count {
                        return Err(rpc_error(format!(
                            "Invalid TVP_ORDER_UNIQUE column ordinal {ord}"
                        )));
                    }
                    if seen_ou[ord - 1] {
                        return Err(rpc_error(format!(
                            "Duplicate TVP_ORDER_UNIQUE column ordinal {ord} (MS-TDS 2.2.5.5.5.2)"
                        )));
                    }
                    seen_ou[ord - 1] = true;
                    if defaulted[ord - 1] {
                        return Err(rpc_error(format!(
                            "TVP_ORDER_UNIQUE ordinal {ord} references a defaulted column \
                             (MS-TDS 2.2.5.5.5.2)"
                        )));
                    }
                    // MS-TDS 2.2.5.5.5.2 calls Reserved1 5BIT, not FRESERVEDBIT.
                    // Requiring zero there is mock policy, not a documented server rejection.
                    if order_flags == 0 || order_flags & !0x07 != 0 || order_flags & 0x03 == 0x03 {
                        return Err(rpc_error(format!(
                            "Invalid TVP_ORDER_UNIQUE flags 0x{order_flags:02x} (MS-TDS 2.2.5.5.5.2)"
                        )));
                    }
                    rest = next;
                }
            }
            TVP_COLUMN_ORDERING_TOKEN => {
                if seen_column_ordering {
                    return Err(rpc_error(
                        "Duplicate TVP_COLUMN_ORDERING token (MS-TDS 2.2.5.5.5.2)",
                    ));
                }
                seen_column_ordering = true;
                let &[n0, n1, ref after_cnt @ ..] = rest else {
                    return Err(rpc_error("Truncated TVP_COLUMN_ORDERING count"));
                };
                let count = usize::from(u16::from_le_bytes([n0, n1]));
                if count != col_count {
                    return Err(rpc_error(format!(
                        "TVP_COLUMN_ORDERING count {count} must match column count {col_count} \
                         (MS-TDS 2.2.5.5.5.2)"
                    )));
                }
                rest = after_cnt;
                let mut seen_ord = vec![false; col_count];
                row_order.clear();
                for _ in 0..count {
                    let &[o0, o1, ref next @ ..] = rest else {
                        return Err(rpc_error("Truncated TVP_COLUMN_ORDERING entry"));
                    };
                    let ord = usize::from(u16::from_le_bytes([o0, o1]));
                    if ord == 0 || ord > col_count {
                        return Err(rpc_error(format!(
                            "Invalid TVP_COLUMN_ORDERING column ordinal {ord}"
                        )));
                    }
                    if seen_ord[ord - 1] {
                        return Err(rpc_error(format!(
                            "Duplicate TVP_COLUMN_ORDERING column ordinal {ord} \
                             (MS-TDS 2.2.5.5.5.2)"
                        )));
                    }
                    seen_ord[ord - 1] = true;
                    row_order.push(ord - 1);
                    rest = next;
                }
            }
            other => {
                return Err(rpc_error(format!(
                    "Unknown TVP optional metadata token 0x{other:02x}"
                )));
            }
        }
    }

    loop {
        let (&tok, after_tok) = rest
            .split_first()
            .ok_or_else(|| rpc_error("Truncated TVP row stream"))?;
        rest = after_tok;
        match tok {
            TVP_END_TOKEN => break,
            TVP_ROW_TOKEN => {
                for &idx in &row_order {
                    if !defaulted[idx] {
                        rest = read_typed_value(cols[idx], rest, false)?.1;
                    }
                }
            }
            other => {
                return Err(rpc_error(format!("Unexpected TVP row token 0x{other:02x}")));
            }
        }
    }
    Ok(rest)
}

fn parse_type_spec(type_id: u8, rest: &[u8]) -> Result<(TdsTypeSpec, &[u8]), ProtocolError> {
    match type_id {
        NULLTYPE => Ok((TdsTypeSpec::Fixed(0), rest)),
        INT1 => Ok((TdsTypeSpec::Fixed(1), rest)),
        BIT => Ok((TdsTypeSpec::Bit, rest)),
        INT2 => Ok((TdsTypeSpec::Fixed(2), rest)),
        INT4 => Ok((TdsTypeSpec::Int4, rest)),
        FLT4 | MONEY4 => Ok((TdsTypeSpec::Fixed(4), rest)),
        MONEY | FLT8 | INT8 => Ok((TdsTypeSpec::Fixed(8), rest)),
        DATETIM4 | DATETIME => {
            let kind = if type_id == DATETIME {
                Temporal::DateTime
            } else {
                Temporal::SmallDateTime
            };
            let nullable = false;
            Ok((TdsTypeSpec::Temporal { kind, nullable }, rest))
        }
        INTN | BITN | FLTN | MONEYN | DATETIMN | GUID => {
            let (&max_len, next) = rest
                .split_first()
                .ok_or_else(|| rpc_error("Truncated nullable type max length"))?;
            let valid = match type_id {
                INTN => matches!(max_len, 1 | 2 | 4 | 8),
                BITN => max_len == 1,
                GUID => max_len == 16,
                _ => matches!(max_len, 4 | 8),
            };
            if !valid {
                return Err(rpc_error(format!(
                    "Invalid max length {max_len} for type 0x{type_id:02x}"
                )));
            }
            let spec = if type_id == INTN && max_len == 4 {
                TdsTypeSpec::IntN4
            } else if type_id == BITN {
                TdsTypeSpec::BitN
            } else if type_id == DATETIMN {
                let kind = if max_len == 8 {
                    Temporal::DateTime
                } else {
                    Temporal::SmallDateTime
                };
                TdsTypeSpec::Temporal {
                    kind,
                    nullable: true,
                }
            } else {
                TdsTypeSpec::ByteLenExact(max_len)
            };
            Ok((spec, next))
        }
        DATEN => Ok((
            TdsTypeSpec::Temporal {
                kind: Temporal::Date,
                nullable: true,
            },
            rest,
        )),
        TIMEN | DATETIME2N | DATETIMEOFFSETN => {
            let (&scale, next) = rest
                .split_first()
                .ok_or_else(|| rpc_error("Truncated temporal scale"))?;
            if time_len(scale).is_none() {
                return Err(rpc_error(format!("Invalid temporal scale: {scale}")));
            }
            let kind = match type_id {
                TIMEN => Temporal::Time(scale),
                DATETIME2N => Temporal::DateTime2(scale),
                _ => Temporal::DateTimeOffset(scale),
            };
            let nullable = true;
            Ok((TdsTypeSpec::Temporal { kind, nullable }, next))
        }
        DECIMALN | NUMERICN => {
            let &[max_len, precision, scale, ref next @ ..] = rest else {
                return Err(rpc_error("Truncated DECIMALN/NUMERICN metadata"));
            };
            // A maximum below the precision's width is valid; values must fit it
            // (MS-TDS 2.2.5.5.1.6, docs/protocols/spec-ambiguities.md).
            if !matches!(max_len, 5 | 9 | 13 | 17)
                || !(1..=38).contains(&precision)
                || scale > precision
            {
                return Err(rpc_error(format!(
                    "Invalid DECIMALN/NUMERICN metadata: max_len={max_len}, precision={precision}, scale={scale}"
                )));
            }
            Ok((TdsTypeSpec::DecimalN { max_len, precision }, next))
        }
        NVARCHAR | NCHAR | BIGVARCHAR | BIGCHAR | BIGVARBINARY | BIGBINARY => {
            let unicode = matches!(type_id, NVARCHAR | NCHAR);
            let has_collation = !matches!(type_id, BIGVARBINARY | BIGBINARY);
            let plp_allowed = matches!(type_id, NVARCHAR | BIGVARCHAR | BIGVARBINARY);
            let meta_len = if has_collation { 7 } else { 2 };
            let meta = rest
                .get(..meta_len)
                .ok_or_else(|| rpc_error("Truncated variable-length type metadata"))?;
            let max_len = u16::from_le_bytes([meta[0], meta[1]]);
            let next = &rest[meta_len..];
            if max_len == u16::MAX && plp_allowed {
                Ok((TdsTypeSpec::Plp { unicode }, next))
            } else if max_len > MAX_BOUNDED_STRING_BYTES || (unicode && !max_len.is_multiple_of(2))
            {
                Err(rpc_error(format!(
                    "Invalid bounded max length {max_len} for type 0x{type_id:02x}"
                )))
            } else {
                Ok((TdsTypeSpec::UShort { max_len, unicode }, next))
            }
        }
        XML => {
            let (&schema_present, mut next) = rest
                .split_first()
                .ok_or_else(|| rpc_error("Truncated XML schema flag"))?;
            match schema_present {
                0 => {}
                1 => {
                    next = read_b_varchar(next)?;
                    next = read_b_varchar(next)?;
                    next = read_us_varchar(next)?;
                }
                _ => {
                    return Err(rpc_error(format!(
                        "Invalid XML schema_present flag: {schema_present}"
                    )));
                }
            }
            Ok((TdsTypeSpec::Plp { unicode: false }, next))
        }
        // MS-TDS 2.2.5.4.2: JSONTYPE (0xF4) has no schema-present byte.
        JSON => Ok((TdsTypeSpec::Plp { unicode: false }, rest)),
        // Spec-valid MS-TDS 2.2.5.4 / 2.2.6.1 types whose wire framing is
        // validated completely before classifying the request as UnsupportedByMock.
        SSVARIANT => {
            let &[b0, b1, b2, b3, ref next @ ..] = rest else {
                return Err(rpc_error("Truncated SQL_VARIANT max length"));
            };
            let max_len = u32::from_le_bytes([b0, b1, b2, b3]);
            if max_len == 0 || max_len > 8009 {
                return Err(rpc_error(format!(
                    "Invalid SQL_VARIANT max length {max_len} (expected 1..=8009, MS-TDS 2.2.5.4.2)"
                )));
            }
            Ok((TdsTypeSpec::UnsupportedSsVariant(max_len), next))
        }
        VECTOR => {
            let &[l0, l1, scale, ref next @ ..] = rest else {
                return Err(rpc_error("Truncated VECTOR type metadata"));
            };
            let max_len = u16::from_le_bytes([l0, l1]);
            let element_size = match scale {
                0 => 4u16,
                1 => 2u16,
                _ => {
                    return Err(rpc_error(format!(
                        "Invalid VECTOR base type scale {scale} (expected 0 or 1)"
                    )));
                }
            };
            if max_len > MAX_BOUNDED_STRING_BYTES
                || max_len < 8 + element_size
                || !(max_len - 8).is_multiple_of(element_size)
            {
                return Err(rpc_error(format!(
                    "Invalid VECTOR metadata: max_len={max_len}, scale={scale}"
                )));
            }
            Ok((TdsTypeSpec::UnsupportedVector { max_len, scale }, next))
        }
        IMAGE | TEXT | NTEXT => {
            let &[b0, b1, b2, b3, ref after_len @ ..] = rest else {
                return Err(rpc_error("Truncated BulkLoad LOB max length"));
            };
            let max_len = u32::from_le_bytes([b0, b1, b2, b3]);
            if max_len > MAX_LONG_LOB_BYTES {
                return Err(rpc_error(format!(
                    "Invalid BulkLoad LOB max length: {max_len} (MS-TDS 2.2.5.4.2)"
                )));
            }
            let after_collation = if matches!(type_id, TEXT | NTEXT) {
                after_len
                    .get(5..)
                    .ok_or_else(|| rpc_error("Truncated BulkLoad LOB collation"))?
            } else {
                after_len
            };
            let (&num_parts, mut next) = after_collation
                .split_first()
                .ok_or_else(|| rpc_error("Truncated BulkLoad LOB TableName part count"))?;
            if !(1..=4).contains(&num_parts) {
                return Err(rpc_error(format!(
                    "Invalid BulkLoad LOB TableName part count {num_parts}"
                )));
            }
            for _ in 0..num_parts {
                next = read_us_varchar(next)?;
            }
            Ok((TdsTypeSpec::UnsupportedBcpLob { type_id, max_len }, next))
        }
        other => Err(rpc_error(format!(
            "Unsupported or invalid TDS type: 0x{other:02x}"
        ))),
    }
}

fn read_typed_value(
    spec: TdsTypeSpec,
    data: &[u8],
    decode_text: bool,
) -> Result<(RpcParamValue, &[u8]), ProtocolError> {
    match spec {
        TdsTypeSpec::Fixed(n) => Ok((
            RpcParamValue::Other,
            data.get(n..)
                .ok_or_else(|| rpc_error("Truncated fixed-width value"))?,
        )),
        TdsTypeSpec::Bit => {
            let (&val, rest) = data
                .split_first()
                .ok_or_else(|| rpc_error("Truncated BIT value"))?;
            if !matches!(val, 0x00 | 0x01) {
                return Err(rpc_error(format!(
                    "Invalid BIT value 0x{val:02x} (expected 0x00 or 0x01, MS-TDS 2.2.5.4.1)"
                )));
            }
            Ok((RpcParamValue::Other, rest))
        }
        TdsTypeSpec::BitN => {
            let (&len, val) = data
                .split_first()
                .ok_or_else(|| rpc_error("Truncated BITN value length"))?;
            match len {
                0 => Ok((RpcParamValue::Other, val)),
                1 => {
                    let (&byte, rest) = val
                        .split_first()
                        .ok_or_else(|| rpc_error("Truncated BITN value"))?;
                    if !matches!(byte, 0x00 | 0x01) {
                        return Err(rpc_error(format!(
                            "Invalid BITN value 0x{byte:02x} (expected 0x00 or 0x01, \
                             MS-TDS 2.2.5.4.2)"
                        )));
                    }
                    Ok((RpcParamValue::Other, rest))
                }
                _ => Err(rpc_error(format!(
                    "Invalid BITN value length {len} for declared width 1"
                ))),
            }
        }
        TdsTypeSpec::Int4 => {
            let bytes: [u8; 4] = data
                .get(..4)
                .ok_or_else(|| rpc_error("Truncated INT4 value"))?
                .try_into()
                .unwrap();
            Ok((RpcParamValue::Int32(i32::from_le_bytes(bytes)), &data[4..]))
        }
        TdsTypeSpec::IntN4 => {
            let (&len, val) = data
                .split_first()
                .ok_or_else(|| rpc_error("Truncated INTN value length"))?;
            if len != 0 && len != 4 {
                return Err(rpc_error(format!(
                    "Invalid INTN value length {len} for max length 4"
                )));
            }
            let bytes = val
                .get(..usize::from(len))
                .ok_or_else(|| rpc_error("Truncated INTN value"))?;
            let parsed = if len == 4 {
                RpcParamValue::Int32(i32::from_le_bytes(bytes.try_into().unwrap()))
            } else {
                RpcParamValue::Other
            };
            Ok((parsed, &val[usize::from(len)..]))
        }
        TdsTypeSpec::ByteLenExact(expected) => {
            let (&len, val) = data
                .split_first()
                .ok_or_else(|| rpc_error("Truncated nullable value length"))?;
            if len != 0 && len != expected {
                return Err(rpc_error(format!(
                    "Invalid value length {len} for declared width {expected}"
                )));
            }
            let rest = val
                .get(usize::from(len)..)
                .ok_or_else(|| rpc_error("Truncated nullable value"))?;
            Ok((RpcParamValue::Other, rest))
        }
        TdsTypeSpec::Temporal { kind, nullable } => {
            let expected = kind.len();
            let (len, val) = if nullable {
                let (&len, val) = data
                    .split_first()
                    .ok_or_else(|| rpc_error("Truncated nullable value length"))?;
                (usize::from(len), val)
            } else {
                (expected, data)
            };
            if len != 0 && len != expected {
                return Err(rpc_error(format!(
                    "Invalid value length {len} for declared width {expected}"
                )));
            }
            let value = val
                .get(..len)
                .ok_or_else(|| rpc_error("Truncated date or time value"))?;
            if len != 0 && !kind.valid(value) {
                return Err(rpc_error(
                    "Date or time value out of range (MS-TDS 2.2.5.5.1.8)",
                ));
            }
            Ok((RpcParamValue::Other, &val[len..]))
        }
        TdsTypeSpec::DecimalN { max_len, precision } => {
            let (&len, val) = data
                .split_first()
                .ok_or_else(|| rpc_error("Truncated DECIMALN/NUMERICN value length"))?;
            if len > max_len {
                return Err(rpc_error(format!(
                    "Invalid DECIMALN/NUMERICN length {len} for max length {max_len}"
                )));
            }
            let bytes = val
                .get(..usize::from(len))
                .ok_or_else(|| rpc_error("Truncated DECIMALN/NUMERICN value"))?;
            if len != 0 && !valid_decimal_value(precision, bytes) {
                return Err(rpc_error(format!(
                    "Invalid DECIMALN/NUMERICN value for precision {precision}, length {len} \
                     (MS-TDS 2.2.5.5.1.6)"
                )));
            }
            Ok((RpcParamValue::Other, &val[usize::from(len)..]))
        }
        TdsTypeSpec::UShort { max_len, unicode } => {
            if unicode {
                read_ushort_utf16(max_len, data, decode_text)
            } else {
                let (_, rest) = read_ushort_bytes(max_len, data)?;
                Ok((RpcParamValue::Other, rest))
            }
        }
        TdsTypeSpec::Plp { unicode } => {
            if unicode {
                read_plp_utf16(data, decode_text)
            } else {
                Ok((RpcParamValue::Other, skip_plp_bytes(data)?))
            }
        }
        TdsTypeSpec::LongLob { max_len, unicode } => {
            let (bytes, rest) = read_long_lob_value(max_len, data)?;
            if unicode && let Some(bytes) = bytes {
                validate_utf16le_alignment(bytes.len())?;
            }
            Ok((RpcParamValue::Other, rest))
        }
        TdsTypeSpec::UnsupportedSsVariant(max_len) => {
            Ok((RpcParamValue::Other, skip_ssvariant_value(max_len, data)?))
        }
        TdsTypeSpec::UnsupportedVector { max_len, scale } => Ok((
            RpcParamValue::Other,
            skip_vector_value(max_len, scale, data)?,
        )),
        TdsTypeSpec::UnsupportedBcpLob { type_id, max_len } => Ok((
            RpcParamValue::Other,
            skip_bcp_lob_value(type_id, max_len, data)?,
        )),
    }
}

/// Reads and validates one `ParameterData` entry (MS-TDS 2.2.6.6, 2.2.5.4).
///
/// Only decodes UTF-16LE into a `String` when `decode_text` is true (lookup
/// inputs); unused Unicode parameters still have their length and 2-byte
/// code-unit alignment checked so unpaired UTF-16 code units preserved by SQL
/// Server are not falsely rejected. Defaulted parameters are validated but
/// excluded from statement and handle lookup. Spec-valid unimplemented parameter types
/// (`UDT`, `TVP`, `SSVARIANT`, `VECTOR`) have their full metadata and value
/// framing validated first and carry `unsupported = Some(...)` so callers can
/// validate the rest of the RPC/batch before returning `UnsupportedByMock`.
fn read_rpc_param(params: &[u8], decode_text: bool) -> Result<ParsedParam<'_>, ProtocolError> {
    let after_name = read_b_varchar(params)?;
    let &[status, type_id, ref after_type @ ..] = after_name else {
        return Err(rpc_error("Truncated RPC parameter status or type"));
    };
    if status & ENCRYPTED_FLAG != 0 {
        return Err(rpc_error(
            "Encrypted RPC parameters require negotiated column encryption",
        ));
    }
    let is_by_ref = status & BY_REF_VALUE_FLAG != 0;
    let is_default = status & DEFAULT_VALUE_FLAG != 0;
    let need_text = decode_text && !is_default;
    let mut unsupported = None;
    let (value, next) = match type_id {
        NTEXT => {
            // 4-byte max length + 5-byte COLLATION (MS-TDS 2.2.5.6).
            let (bytes, rest) = read_long_lob(after_type, 5)?;
            match bytes {
                None => (RpcParamValue::Other, rest),
                Some(bytes) => {
                    validate_utf16le_alignment(bytes.len())?;
                    let value = if need_text {
                        RpcParamValue::Text(decode_utf16le(bytes)?)
                    } else {
                        RpcParamValue::Other
                    };
                    (value, rest)
                }
            }
        }
        TEXT => (RpcParamValue::Other, read_long_lob(after_type, 5)?.1),
        IMAGE => (RpcParamValue::Other, read_long_lob(after_type, 0)?.1),
        // Spec-valid MS-TDS 2.2.6.6 RPC parameter types not yet implemented by this mock.
        // Kept out of `parse_type_spec` so BulkLoad still rejects both as violations (MS-TDS 2.2.6.1).
        UDT => {
            let rest = skip_udt_rpc_param(after_type)?;
            unsupported = Some("RPC parameter TDS type 0xf0 is not supported by the mock".into());
            (RpcParamValue::Other, rest)
        }
        TVP => {
            // MS-TDS 2.2.6.6 requires both flags clear for TVPs; 2.2.5.1
            // requires ignoring FRESERVEDBIT on receipt.
            if status & (BY_REF_VALUE_FLAG | DEFAULT_VALUE_FLAG) != 0 {
                return Err(rpc_error(format!(
                    "TVP parameter StatusFlags must not set fByRefValue or fDefaultValue, \
                     got 0x{status:02x} (MS-TDS 2.2.6.6 / 2.2.5.5.5.1)"
                )));
            }
            let rest = skip_tvp_rpc_param(after_type)?;
            unsupported = Some("RPC parameter TDS type 0xf3 is not supported by the mock".into());
            (RpcParamValue::Other, rest)
        }
        _ => {
            let (spec, val_data) = parse_type_spec(type_id, after_type)?;
            if let Some(id) = spec.unsupported_type_id() {
                unsupported = Some(format!("TDS type 0x{id:02x} is not supported by the mock"));
            }
            read_typed_value(spec, val_data, need_text)?
        }
    };
    Ok(ParsedParam {
        value,
        output_name: is_by_ref.then_some(&params[..params.len() - after_name.len()]),
        is_default,
        unsupported,
        raw: &params[..params.len() - next.len()],
        rest: next,
    })
}

fn find_in_fallback_slices<'a>(
    registry: &QueryRegistry,
    slices: impl IntoIterator<Item = &'a [u8]>,
) -> Option<String> {
    slices
        .into_iter()
        .filter_map(|slice| registry.find_by_contained_utf16_text(slice))
        .max_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
        .map(str::to_string)
}

/// Validates every subsequent `RPCReqBatch` following `BatchFlag` (`0xFF`) or
/// `NoExecFlag` (`0xFE`) against `MS-TDS 2.2.6.6` so malformed trailing bytes
/// (including truncated UDT/TVP/SQL_VARIANT/VECTOR parameters) still surface as
/// `ProtocolError::Protocol` while spec-valid multi-RPC batches surface as
/// `ProtocolError::UnsupportedByMock`.
fn validate_trailing_rpc_batch(mut rest: &[u8]) -> Result<(), ProtocolError> {
    while !rest.is_empty() {
        let target = parse_rpc_call_after_headers(rest)?;
        let mut params = target.params();
        rest = &[];
        while !params.is_empty() {
            match params[0] {
                RPC_BATCH_FLAG | RPC_NO_EXEC_FLAG => {
                    rest = &params[1..];
                    break;
                }
                _ => {
                    let param = read_rpc_param(params, false)?;
                    params = param.rest;
                }
            }
        }
    }
    Ok(())
}

/// Validates the complete `ParameterData` stream and optional trailing
/// `BatchFlag` (`0xFF`) / `NoExecFlag` (`0xFE`) terminator (`MS-TDS 2.2.6.6`)
/// before dispatch or state mutation.
fn parse_rpc_parameters<'a>(
    mut rest: &'a [u8],
    statement_index: Option<usize>,
) -> Result<ParsedRpcParams<'a>, ProtocolError> {
    let mut first_int = None;
    let mut invalid_prepare_option = false;
    let mut first_output_name = None;
    let mut statement = None;
    let mut non_default_params = Vec::new();
    let mut first_unsupported: Option<String> = None;
    let mut index = 0usize;

    while !matches!(rest, [] | [RPC_BATCH_FLAG | RPC_NO_EXEC_FLAG, ..]) {
        let param = read_rpc_param(rest, statement_index == Some(index))?;
        first_unsupported = first_unsupported.or(param.unsupported);
        if !param.is_default {
            non_default_params.push(param.raw);
        }
        if index == 0 {
            first_output_name = param.output_name;
        }
        match (index, param.value) {
            (0, RpcParamValue::Int32(handle)) if !param.is_default => first_int = Some(handle),
            // sp_prepare checks the encoded INT even with fDefaultValue (MS-TDS 2.2.6.6,
            // docs/protocols/spec-ambiguities.md).
            (3, value) => invalid_prepare_option = !matches!(value, RpcParamValue::Int32(1)),
            (_, RpcParamValue::Text(stmt)) => statement = Some(stmt),
            _ => {}
        }
        rest = param.rest;
        index += 1;
    }
    // MS-TDS 2.2.6.6: ignore a final BatchFlag; only a final NoExecFlag suppresses execution.
    let no_exec = rest.first() == Some(&RPC_NO_EXEC_FLAG);
    if rest.len() > 1 {
        validate_trailing_rpc_batch(&rest[1..])?;
        first_unsupported.get_or_insert_with(|| {
            let flag = if no_exec { "NoExecFlag" } else { "BatchFlag" };
            format!("Multi-RPC batches after {flag} are not supported by the mock")
        });
    }
    if let Some(msg) = first_unsupported {
        return Err(ProtocolError::UnsupportedByMock(msg));
    }

    Ok(ParsedRpcParams {
        count: index,
        first_int,
        invalid_prepare_option,
        first_output_name,
        statement,
        non_default_params,
        no_exec,
    })
}

/// Reads and validates an RPC request body (MS-TDS 2.2.6.6): `ALL_HEADERS`,
/// either `0xFFFF` + `ProcID` (`1..=15`) or a bounded `ProcName` (`<= 1,046`
/// bytes, with recognized system procedure names normalized to `ProcID`),
/// `OptionFlags`, and the complete `ParameterData` stream + optional trailing
/// `BatchFlag`/`NoExecFlag`. Returns `Ok(None)` for any other valid procedure
/// called by name, `Err(ProtocolError::UnsupportedByMock)` for spec-valid
/// multi-RPC batches or unimplemented parameter types, and
/// `Err(ProtocolError::Protocol)` for malformed headers, parameters, or tails.
pub fn parse_rpc_proc_call(body: &[u8]) -> Result<Option<RpcProcCall>, ProtocolError> {
    let target = parse_rpc_target(body)?;
    let parsed = parse_rpc_parameters(target.params(), None)?;
    match target {
        RpcTarget::ProcId { proc_id, .. } => Ok(Some(RpcProcCall {
            proc_id,
            first_int: parsed.first_int,
        })),
        RpcTarget::Named { .. } => Ok(None),
    }
}

/// The mock's answer to one RPC request.
#[derive(Debug)]
pub struct RpcAnswer {
    /// The system procedure the request called (by `ProcID` or normalized
    /// name), if it did.
    pub call: Option<RpcProcCall>,
    /// How long to hold `response` back.
    pub delay: Option<Duration>,
    pub response: BytesMut,
}

/// The queries `sp_prepare` and `sp_prepexec` prepared on one connection, by
/// handle. SQL Server's handles belong to the connection, so every MARS session
/// can run and free them.
#[derive(Debug, Default)]
pub struct PreparedPlans {
    last_handle: i32,
    queries: HashMap<i32, String>,
}

impl PreparedPlans {
    /// Drops prepared handles on connection reset (MS-TDS 2.2.3.1.2) while
    /// keeping subsequent handle IDs monotonic.
    pub(crate) fn clear_plans(&mut self) {
        self.queries.clear();
    }

    /// Answers the RPC request `body` from `registry`.
    ///
    /// Parses and validates the entire `MS-TDS 2.2.6.6` request header,
    /// complete `ParameterData` stream, and trailing `BatchFlag`/`NoExecFlag`
    /// terminator before dispatching or mutating handle state. Returns `Err`
    /// for malformed wire framing, undefined `ProcID`, overlong `ProcName`
    /// (`> 1,046` bytes), invalid parameter metadata/values, or unnegotiated
    /// `fEncrypted` parameters (`ProtocolError::Protocol`), and
    /// `ProtocolError::UnsupportedByMock` for spec-valid unimplemented system
    /// procedures (`sp_cursor*`, `sp_prepexecrpc`), multi-RPC batches, or
    /// unimplemented parameter types, keeping errors distinct from valid lookup
    /// misses (which return `Ok` with a lone DONE after [`RPC_DELAY_KEY`]'s
    /// delay). A trailing `NoExecFlag` (`0xFE`) suppresses execution without
    /// mutating handles and returns `ERROR` followed by `DONEPROC (DONE_ERROR)`
    /// (`MS-TDS 2.2.6.6`).
    ///
    /// Implemented MS-TDS 2.2.6.6 system procedures (`sp_executesql`,
    /// `sp_prepare`, `sp_prepexec`, `sp_execute`, `sp_unprepare`) work
    /// identically whether encoded by `ProcID` or by `ProcName` (optionally
    /// `sys.`/`dbo.`-qualified and bracket-delimited). `sp_prepare` describes
    /// a single registered rowset without executing it when `@options` is
    /// omitted or INT 1. It requires an output handle (error 591); invalid
    /// options return error 214 and a NULL handle. A registered `terminal_error`
    /// fails preparation without allocating a handle. `sp_prepexec`
    /// allocates a handle and returns rows alongside `@handle`, refusing a
    /// by-value handle with error 591 before releasing or running anything;
    /// both echo the request's handle name. `sp_execute`
    /// runs a handle's query and `sp_unprepare` frees it; `sp_executesql`
    /// matches `@stmt` exactly and runs it. Server-cursor procedures
    /// (`sp_cursor*`, `ProcID 1..=9`) and `sp_prepexecrpc` (`ProcID 14`) are
    /// validated for wire framing and return `ProtocolError::UnsupportedByMock`.
    /// Other named procedures try an exact procedure-name match first and
    /// otherwise fall back to [`QueryRegistry::find_by_contained_utf16_text`].
    pub fn answer(
        &mut self,
        body: &[u8],
        registry: &QueryRegistry,
    ) -> Result<RpcAnswer, ProtocolError> {
        let target = parse_rpc_target(body)?;
        let proc_id = match &target {
            RpcTarget::ProcId { proc_id, .. } => Some(*proc_id),
            RpcTarget::Named { .. } => None,
        };
        let stmt_index = proc_id.and_then(statement_param_index);
        let parsed = parse_rpc_parameters(target.params(), stmt_index)?;
        let call = proc_id.map(|proc_id| RpcProcCall {
            proc_id,
            first_int: parsed.first_int,
        });
        // MS-TDS 2.2.6.6: only sp_prepare has @options here (docs/protocols/spec-ambiguities.md).
        let error = match (proc_id, parsed.first_output_name) {
            _ if parsed.no_exec => Some((590, 1, "RPC was aborted without execution.", None)),
            (Some(SP_PREPARE), None) if parsed.count >= 3 => Some((
                591,
                52,
                "sp_prepare: The formal parameter \"@handle\" was defined as OUTPUT, \
                 but the actual parameter was not declared as OUTPUT.",
                None,
            )),
            (Some(SP_PREPEXEC), None) if parsed.count >= 3 => Some((
                591,
                53,
                "sp_prepexec: The formal parameter \"@handle\" was defined as OUTPUT, \
                 but the actual parameter was not declared as OUTPUT.",
                None,
            )),
            (Some(SP_PREPARE), Some(name)) if parsed.invalid_prepare_option => Some((
                214,
                3,
                "Procedure expects parameter '@options' of type 'int'.",
                Some(name),
            )),
            _ => None,
        };
        let held = call
            .and_then(|call| call.first_int)
            .filter(|handle| self.queries.contains_key(handle));
        if matches!(proc_id, Some(SP_PREPARE | SP_PREPEXEC))
            && !parsed.no_exec
            && parsed.count >= 3
            && parsed.first_output_name.is_some()
            && let Some(old_handle) = held
        {
            // MS-TDS 2.2.6.6: SQL Server 2025 frees a live OUTPUT @handle on
            // both sp_prepare and sp_prepexec (with >= 3 args and without
            // NoExecFlag) even when the call subsequently fails with 214 or
            // 208 (docs/protocols/spec-ambiguities.md).
            self.queries.remove(&old_handle);
        }
        if let Some((number, state, message, null_handle)) = error {
            return Ok(RpcAnswer {
                call,
                delay: None,
                response: build_procedure_error_done_response(number, state, message, null_handle),
            });
        }
        if let Some(id @ (SP_CURSOR..=SP_CURSORCLOSE | SP_PREPEXECRPC)) = proc_id {
            return Err(ProtocolError::UnsupportedByMock(format!(
                "System RPC ProcID {id} is not supported by the mock"
            )));
        }
        let unmatched_delay = registry.get(RPC_DELAY_KEY).and_then(|r| r.delay);
        let query = match target {
            RpcTarget::ProcId {
                proc_id: SP_UNPREPARE,
                ..
            } => {
                if parsed.count == 1
                    && let Some(handle) = held
                {
                    self.queries.remove(&handle);
                    return Ok(RpcAnswer {
                        call,
                        delay: unmatched_delay,
                        response: build_procedure_done_response(),
                    });
                }
                None
            }
            RpcTarget::ProcId {
                proc_id: SP_EXECUTE,
                ..
            } => held.map(|handle| self.queries[&handle].clone()),
            RpcTarget::ProcId { .. } if stmt_index.is_some() => {
                parsed.statement.map(|stmt| stmt.to_uppercase())
            }
            RpcTarget::Named {
                name, name_bytes, ..
            } => {
                if registry.get(&name).is_some() {
                    Some(name.to_uppercase())
                } else {
                    find_in_fallback_slices(
                        registry,
                        std::iter::once(name_bytes).chain(parsed.non_default_params),
                    )
                }
            }
            RpcTarget::ProcId { .. } => None,
        };
        let Some((query, registered)) =
            query.and_then(|query| registry.get(&query).map(|registered| (query, registered)))
        else {
            return Ok(RpcAnswer {
                call,
                delay: unmatched_delay,
                response: build_done_response(),
            });
        };
        let data_classification = registry.data_classification(&query);
        let following = registry.following_result_sets(&query);
        let trailing_info = registry.trailing_info(&query);
        let preparing = matches!(proc_id, Some(SP_PREPARE | SP_PREPEXEC))
            && registered.terminal_error.is_none();
        let return_handle = if preparing {
            self.last_handle += 1;
            self.queries.insert(self.last_handle, query);
            parsed
                .first_output_name
                .map(|name| (name, self.last_handle))
        } else {
            None
        };
        let response = if proc_id == Some(SP_PREPARE)
            && let Some((name, handle)) = return_handle
        {
            let (columns, status) = if following.is_empty() {
                (&registered.columns[..], 0)
            } else {
                (&[][..], 8182)
            };
            build_procedure_prepare_response(columns, status, name, handle)
        } else {
            build_procedure_results_with_handle(
                registered,
                data_classification,
                following,
                trailing_info,
                return_handle,
            )
        };
        Ok(RpcAnswer {
            call,
            delay: registered.delay,
            response,
        })
    }
}

/// Validates a client `BulkLoadBCP` (`0x07`, `MS-TDS 2.2.6.1`) token stream:
/// `COLMETADATA (0x81) -> ROW (0xD1)* -> DONE (0xFD)`, returning the validated
/// row count. Accepts both the 9-byte client BCP `DONE` (4-byte row count, as
/// emitted by `.NET SqlBulkCopy` / `mssql-tds`) and the 13-byte TDS 7.2+ `DONE`
/// (`MS-TDS 2.2.7.6`), rejecting truncated tokens, invalid metadata/widths,
/// unnegotiated `fEncrypted` columns, and trailing bytes after `DONE`.
pub(crate) fn validate_bulk_load_stream(body: &[u8]) -> Result<u64, ProtocolError> {
    let (&0x81, rest) = body
        .split_first()
        .ok_or_else(|| rpc_error("Empty BulkLoad body; expected COLMETADATA (0x81)"))?
    else {
        return Err(rpc_error(format!(
            "BulkLoad stream must start with COLMETADATA (0x81), got 0x{:02x}",
            body[0]
        )));
    };
    let &[c0, c1, ref rest @ ..] = rest else {
        return Err(rpc_error("Truncated BulkLoad COLMETADATA column count"));
    };
    let col_count = u16::from_le_bytes([c0, c1]);
    if col_count == u16::MAX {
        return Err(rpc_error(
            "BulkLoad COLMETADATA cannot be NO_METADATA (0xFFFF)",
        ));
    }
    let mut rest = rest;
    let mut cols = Vec::with_capacity(usize::from(col_count));
    let mut first_unsupported: Option<String> = None;
    for _ in 0..col_count {
        let head = rest
            .get(..7)
            .ok_or_else(|| rpc_error("Truncated BulkLoad column descriptor"))?;
        // MS-TDS 2.2.7.4 / 2.2.6.1: in BulkLoad COLMETADATA, bit 11 (0x0800)
        // is fEncrypted (unlike TVP_COLMETADATA's ignored usReserved).
        if u16::from_le_bytes([head[4], head[5]]) & 0x0800 != 0 {
            return Err(rpc_error(
                "Encrypted BulkLoad columns require negotiated encryption",
            ));
        }
        // MS-TDS 2.2.6.1 forbids XMLTYPE in INSERT BULK; send XML as NVARCHAR.
        if head[6] == XML {
            return Err(rpc_error(
                "XMLTYPE (0xF1) is not allowed in BulkLoad (MS-TDS 2.2.6.1)",
            ));
        }
        let (spec, after_type) = parse_type_spec(head[6], &rest[7..])?;
        if first_unsupported.is_none()
            && let Some(id) = spec.unsupported_type_id()
        {
            first_unsupported = Some(format!("TDS type 0x{id:02x} is not supported by the mock"));
        }
        rest = read_b_varchar(after_type)?;
        cols.push(spec);
    }

    let mut rows = 0u64;
    while let Some((&0xD1, after_row)) = rest.split_first() {
        rest = after_row;
        for &spec in &cols {
            rest = read_typed_value(spec, rest, false)?.1;
        }
        rows += 1;
    }

    let Some((&0xFD, after_done)) = rest.split_first() else {
        return Err(rpc_error(
            "BulkLoad stream missing terminal DONE (0xFD) token",
        ));
    };
    if !matches!(after_done.len(), 8 | 12) {
        return Err(rpc_error(format!(
            "Invalid BulkLoad terminal DONE body length: {} (expected 8 or 12)",
            after_done.len()
        )));
    }
    // MS-TDS 2.2.7.6: Status MUST be a bitwise OR of defined DONE flags only.
    const DONE_STATUS_DEFINED: u16 = 0x0001 | 0x0002 | 0x0004 | 0x0010 | 0x0020 | 0x0100;
    let status = u16::from_le_bytes([after_done[0], after_done[1]]);
    if status & !DONE_STATUS_DEFINED != 0 {
        return Err(rpc_error(format!(
            "Invalid BulkLoad terminal DONE status: 0x{status:04x} (MS-TDS 2.2.7.6)"
        )));
    }
    if let Some(msg) = first_unsupported {
        return Err(ProtocolError::UnsupportedByMock(msg));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::test_oracle::{assert_prepare_columns, assert_prepare_option_error};
    use crate::protocol::{PACKET_HEADER_SIZE, ProtocolError, build_procedure_results};
    use crate::query_response::{
        ColumnDefinition, ColumnValue, QueryResponse, ResultSetResponse, Row, SqlDataType,
        TerminalError,
    };

    /// An RPC request body calling `proc_id` (MS-TDS 2.2.6.6) whose parameters
    /// are `params`, after an autocommit `ALL_HEADERS` (2.2.5.3).
    fn rpc_body(proc_id: u16, params: &[u8]) -> Vec<u8> {
        let mut body = vec![22, 0, 0, 0, 18, 0, 0, 0, 2, 0];
        body.extend_from_slice(&[0; 8]);
        body.extend_from_slice(&[1, 0, 0, 0]);
        body.extend_from_slice(&[0xFF, 0xFF]);
        body.extend_from_slice(&proc_id.to_le_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(params);
        body
    }

    const COLLATION: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];

    fn utf16le(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn param_prefix(name: &str, status: u8) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut out = vec![u8::try_from(units.len()).unwrap()];
        for unit in units {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.push(status);
        out
    }

    /// An unnamed INT parameter `[name length, status, INTN, max length, length, value]`.
    fn int_param(value: i32) -> Vec<u8> {
        let mut param = vec![0, 0, INTN, 4, 4];
        param.extend_from_slice(&value.to_le_bytes());
        param
    }

    fn null_int_param(name: &str, status: u8) -> Vec<u8> {
        let mut param = param_prefix(name, status);
        param.extend_from_slice(&[INTN, 4, 0]);
        param
    }

    /// An `NVARCHAR(MAX)` PLP parameter (`MS-TDS 2.2.5.2.3`, `2.2.5.4.4`),
    /// matching what `mssql-tds` sends for `@params` and `@stmt`.
    fn nvarchar_max_param(name: &str, text: Option<&str>) -> Vec<u8> {
        let mut param = param_prefix(name, 0);
        param.extend_from_slice(&[0xE7, 0xFF, 0xFF]);
        param.extend_from_slice(&COLLATION);
        match text {
            None => param.extend_from_slice(&u64::MAX.to_le_bytes()),
            Some(text) => {
                param.extend_from_slice(&(u64::MAX - 1).to_le_bytes());
                let bytes = utf16le(text);
                if !bytes.is_empty() {
                    param.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
                    param.extend_from_slice(&bytes);
                }
                param.extend_from_slice(&0u32.to_le_bytes());
            }
        }
        param
    }

    fn nvarchar_param(name: &str, text: Option<&str>) -> Vec<u8> {
        let mut param = param_prefix(name, 0);
        param.push(0xE7);
        param.extend_from_slice(&8000u16.to_le_bytes());
        param.extend_from_slice(&COLLATION);
        match text {
            None => param.extend_from_slice(&u16::MAX.to_le_bytes()),
            Some(text) => {
                let bytes = utf16le(text);
                param.extend_from_slice(&u16::try_from(bytes.len()).unwrap().to_le_bytes());
                param.extend_from_slice(&bytes);
            }
        }
        param
    }

    fn nchar_param(name: &str, text: Option<&str>) -> Vec<u8> {
        let mut param = param_prefix(name, 0);
        param.push(0xEF);
        param.extend_from_slice(&8000u16.to_le_bytes());
        param.extend_from_slice(&COLLATION);
        match text {
            None => param.extend_from_slice(&u16::MAX.to_le_bytes()),
            Some(text) => {
                let bytes = utf16le(text);
                param.extend_from_slice(&u16::try_from(bytes.len()).unwrap().to_le_bytes());
                param.extend_from_slice(&bytes);
            }
        }
        param
    }

    fn ntext_param(name: &str, text: Option<&str>) -> Vec<u8> {
        let mut param = param_prefix(name, 0);
        param.push(0x63);
        match text {
            None => {
                param.extend_from_slice(&0u32.to_le_bytes());
                param.extend_from_slice(&COLLATION);
                param.extend_from_slice(&u32::MAX.to_le_bytes());
            }
            Some(text) => {
                let bytes = utf16le(text);
                let len = u32::try_from(bytes.len()).unwrap();
                param.extend_from_slice(&len.to_le_bytes());
                param.extend_from_slice(&COLLATION);
                param.extend_from_slice(&len.to_le_bytes());
                param.extend_from_slice(&bytes);
            }
        }
        param
    }

    /// `sp_prepexec`: NULL output `@handle`, empty `@params`, and `@stmt`
    /// encoded as MS-TDS 2.2.6.6 `ParameterData`.
    fn prepexec_body(sql: &str) -> Vec<u8> {
        let mut params = null_int_param("", 0x01);
        params.extend_from_slice(&nvarchar_max_param("", Some("")));
        params.extend_from_slice(&nvarchar_max_param("", Some(sql)));
        rpc_body(SP_PREPEXEC, &params)
    }

    fn stmt_params(proc_id: u16, sql: &str) -> Vec<u8> {
        let mut params = Vec::new();
        match proc_id {
            10 => {
                params.extend_from_slice(&nvarchar_max_param("", Some(sql)));
                params.extend_from_slice(&nvarchar_max_param("", Some("")));
            }
            2 => {
                params.extend_from_slice(&null_int_param("", 0x01));
                params.extend_from_slice(&nvarchar_max_param("", Some(sql)));
            }
            3 | 11 | 13 => {
                params.extend_from_slice(&null_int_param("", 0x01));
                params.extend_from_slice(&nvarchar_max_param("", Some("")));
                params.extend_from_slice(&nvarchar_max_param("", Some(sql)));
            }
            5 => {
                params.extend_from_slice(&null_int_param("", 0x01));
                params.extend_from_slice(&null_int_param("", 0x01));
                params.extend_from_slice(&nvarchar_max_param("", Some("")));
                params.extend_from_slice(&nvarchar_max_param("", Some(sql)));
            }
            other => panic!("unexpected statement ProcID {other}"),
        }
        params
    }

    fn stmt_rpc_body(proc_id: u16, sql: &str) -> Vec<u8> {
        rpc_body(proc_id, &stmt_params(proc_id, sql))
    }

    fn rows(column: &str, value: i32) -> QueryResponse {
        QueryResponse::new(
            vec![ColumnDefinition::new(column, SqlDataType::Int)],
            vec![Row::new(vec![ColumnValue::Int(value)])],
        )
    }

    fn payload(packet: &BytesMut) -> &[u8] {
        &packet[PACKET_HEADER_SIZE..]
    }

    #[test]
    fn parse_rpc_proc_call_reads_the_procedure_and_its_int_handle() {
        assert_eq!(
            parse_rpc_proc_call(&rpc_body(SP_EXECUTE, &int_param(-7))).unwrap(),
            Some(RpcProcCall {
                proc_id: 12,
                first_int: Some(-7)
            })
        );
        let mut named = vec![7];
        named.extend("@handle".encode_utf16().flat_map(u16::to_le_bytes));
        named.extend_from_slice(&[0x01, INTN, 4, 4, 0x34, 0x12, 0, 0]);
        assert_eq!(
            parse_rpc_proc_call(&rpc_body(SP_UNPREPARE, &named)).unwrap(),
            Some(RpcProcCall {
                proc_id: 15,
                first_int: Some(0x1234)
            })
        );
        assert_eq!(
            parse_rpc_proc_call(&prepexec_body("SELECT 1")).unwrap(),
            Some(RpcProcCall {
                proc_id: 13,
                first_int: None
            }),
            "a NULL @handle has no value"
        );
        assert_eq!(
            parse_rpc_proc_call(&rpc_body(SP_EXECUTE, &[])).unwrap(),
            Some(RpcProcCall {
                proc_id: 12,
                first_int: None
            })
        );

        // Valid non-4-byte INTN widths (1, 2, 8) and their NULL forms parse
        // cleanly without reporting an i32 handle.
        for valid_non_int4 in [
            vec![0, 0, INTN, 1, 0],
            vec![0, 0, INTN, 1, 1, 7],
            vec![0, 0, INTN, 2, 0],
            vec![0, 0, INTN, 2, 2, 7, 0],
            vec![0, 0, INTN, 8, 0],
            vec![0, 0, INTN, 8, 8, 7, 0, 0, 0, 0, 0, 0, 0],
        ] {
            assert_eq!(
                parse_rpc_proc_call(&rpc_body(SP_EXECUTE, &valid_non_int4)).unwrap(),
                Some(RpcProcCall {
                    proc_id: SP_EXECUTE,
                    first_int: None,
                }),
                "{valid_non_int4:02X?}"
            );
        }

        // Valid named non-system procedure returns Ok(None), distinct from Err.
        let mut by_name = vec![22, 0, 0, 0, 18, 0, 0, 0, 2, 0];
        by_name.extend_from_slice(&[0; 12]);
        by_name.extend_from_slice(&[2, 0, b'p', 0, b'r', 0, 0, 0]);
        assert_eq!(parse_rpc_proc_call(&by_name).unwrap(), None);

        // Fixed INT4 (0x38) handle is decoded; unnegotiated fEncrypted params are rejected.
        let int4_param = [0, 0, INT4, 0x34, 0x12, 0, 0];
        assert_eq!(
            parse_rpc_proc_call(&rpc_body(SP_EXECUTE, &int4_param)).unwrap(),
            Some(RpcProcCall {
                proc_id: SP_EXECUTE,
                first_int: Some(0x1234),
            })
        );
        for encrypted in [
            vec![0, ENCRYPTED_FLAG, INTN, 4, 4, 1, 0, 0, 0],
            vec![0, ENCRYPTED_FLAG, INT4, 1, 0, 0, 0],
        ] {
            assert!(
                matches!(
                    parse_rpc_proc_call(&rpc_body(SP_EXECUTE, &encrypted)),
                    Err(ProtocolError::Protocol(_))
                ),
                "{encrypted:02X?}"
            );
        }

        // ALL_HEADERS requires a valid Transaction Descriptor header
        // (MS-TDS 2.2.5.3); TotalLength < 4 or an empty 4-byte ALL_HEADERS are
        // rejected even when valid-looking ProcID bytes follow.
        for bad_hdr in [
            [0, 0, 0, 0, 0xFF, 0xFF, 12, 0, 0, 0],
            [3, 0, 0, 0, 0xFF, 0xFF, 12, 0, 0, 0],
            [4, 0, 0, 0, 0xFF, 0xFF, 12, 0, 0, 0],
        ] {
            assert!(
                matches!(
                    parse_rpc_proc_call(&bad_hdr),
                    Err(ProtocolError::Protocol(_))
                ),
                "{bad_hdr:02X?}"
            );
        }

        let whole = rpc_body(SP_EXECUTE, &int_param(7));
        for len in [0, 3, 21, 24, 26, 29, 30, 31, 32, 35] {
            assert!(
                matches!(
                    parse_rpc_proc_call(&whole[..len]),
                    Err(ProtocolError::Protocol(_))
                ),
                "cut at {len}"
            );
        }

        // Invalid INTN declared widths or mismatched non-NULL value lengths
        // fail parsing instead of silently returning None.
        for bad_intn in [
            vec![0, 0, INTN, 0, 0],
            vec![0, 0, INTN, 3, 0],
            vec![0, 0, INTN, 3, 3, 1, 2, 3],
            vec![0, 0, INTN, 4, 1, 1],
            vec![0, 0, INTN, 4, 2, 1, 2],
            vec![0, 0, INTN, 4, 3, 1, 2, 3],
            vec![0, 0, INTN, 4, 5, 1, 2, 3, 4, 5],
            vec![0, 0, INTN, 8, 4, 1, 2, 3, 4],
            vec![0, 0, INT4, 1, 2],
        ] {
            assert!(
                matches!(
                    parse_rpc_proc_call(&rpc_body(SP_EXECUTE, &bad_intn)),
                    Err(ProtocolError::Protocol(_))
                ),
                "{bad_intn:02X?}"
            );
        }
    }

    /// The tail of `sp_prepexec`'s answer, from the MS-TDS 2.2.7.18, 2.2.7.19
    /// and 2.2.7.8 layouts and the 4.9 example.
    #[test]
    fn a_prepexec_answer_ends_with_status_handle_and_doneproc() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        let answer = PreparedPlans::default()
            .answer(&prepexec_body("SELECT 1"), &registry)
            .unwrap();

        // An unnamed handle echoed with flags 0, as LocalDB 17.0.4025.3 answers.
        let mut tail = vec![0x79, 0, 0, 0, 0, 0xAC, 0, 0, 0];
        tail.extend_from_slice(&[0x01, 0, 0, 0, 0, 0x00, 0x00, 0x26, 4, 4, 1, 0, 0, 0]);
        tail.extend_from_slice(&[0xFE, 0, 0, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(
            payload(&answer.response).ends_with(&tail),
            "{:02X?}",
            answer.response
        );
        let done_in_proc = payload(&answer.response).len() - tail.len() - 13;
        assert_eq!(
            payload(&answer.response)[done_in_proc..done_in_proc + 5],
            [0xFF, 0x01, 0x00, 0xC1, 0x00],
            "the result set closes with DONEINPROC (MORE)"
        );
    }

    #[test]
    fn a_handle_runs_its_own_query_until_it_is_unprepared() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        registry.register(
            "SELECT 2",
            rows("b", 2).with_delay(Duration::from_millis(5)),
        );
        registry.register(
            RPC_DELAY_KEY,
            QueryResponse::new(Vec::new(), Vec::new()).with_delay(Duration::from_secs(3)),
        );
        let mut plans = PreparedPlans::default();
        let first = plans.answer(&prepexec_body("SELECT 1"), &registry).unwrap();
        let second = plans.answer(&prepexec_body("SELECT 2"), &registry).unwrap();
        let b = registry.get("SELECT 2").unwrap();
        assert_eq!(
            second.response,
            build_procedure_results(b, &[], &[], &[], Some(2))
        );
        assert_ne!(first.response, second.response);

        let execute = |plans: &mut PreparedPlans, handle| {
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(handle)), &registry)
                .unwrap()
        };
        let ran = execute(&mut plans, 2);
        assert_eq!(
            ran.response,
            build_procedure_results(b, &[], &[], &[], None)
        );
        assert_eq!(ran.delay, Some(Duration::from_millis(5)));

        let unprepare = |plans: &mut PreparedPlans, handle| {
            plans
                .answer(&rpc_body(SP_UNPREPARE, &int_param(handle)), &registry)
                .unwrap()
        };
        let freed = unprepare(&mut plans, 1);
        assert_eq!(freed.response, build_procedure_done_response());
        assert_eq!(freed.delay, Some(Duration::from_secs(3)));
        let gone = execute(&mut plans, 1);
        assert_eq!(gone.response, build_done_response());
        assert_eq!(gone.delay, Some(Duration::from_secs(3)));

        // A handle this connection never issued is answered like any unmatched RPC.
        assert_eq!(unprepare(&mut plans, 9).response, build_done_response());
        assert_eq!(
            execute(&mut plans, 2).response,
            build_procedure_results(b, &[], &[], &[], None)
        );
    }

    #[test]
    fn a_failing_prepexec_issues_no_handle() {
        let mut registry = QueryRegistry::new();
        let mut failing = rows("a", 1);
        failing.terminal_error = Some(TerminalError::new(208, 16, "Invalid object name 't'."));
        registry.register("SELECT * FROM T", failing);
        registry.register("SELECT 1", rows("a", 1));
        let mut plans = PreparedPlans::default();

        let failed = plans
            .answer(&prepexec_body("SELECT * FROM T"), &registry)
            .unwrap();
        let failing = registry.get("SELECT * FROM T").unwrap();
        assert_eq!(
            failed.response,
            build_procedure_results(failing, &[], &[], &[], None)
        );
        // Pin the procedure token family directly: ERROR (0xAA), DONEINPROC
        // (0xFF, MORE | ERROR = 0x0003), RETURNSTATUS (0x79 0), no RETURNVALUE
        // (0xAC), and DONEPROC (0xFE, DONE_ERROR = 0x0002, CurCmd = 0x00E0).
        let tokens = payload(&failed.response);
        assert_eq!(tokens[0], 0xAA, "starts with ERROR token");
        let tail = [
            0xFF, 0x03, 0x00, 0xC1, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, // DONEINPROC (MORE | ERROR)
            0x79, 0, 0, 0, 0, // RETURNSTATUS 0
            0xFE, 0x02, 0x00, 0xE0, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, // DONEPROC (DONE_ERROR)
        ];
        assert!(
            tokens.ends_with(&tail),
            "expected DONEINPROC(MORE|ERROR) + RETURNSTATUS + DONEPROC(ERROR), got {:02X?}",
            tokens
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "no handle was issued for the failing prepare"
        );

        let next = plans.answer(&prepexec_body("SELECT 1"), &registry).unwrap();
        let one = registry.get("SELECT 1").unwrap();
        assert_eq!(
            next.response,
            build_procedure_results(one, &[], &[], &[], Some(1))
        );

        // Variant: sp_prepexec whose second result set ends with a terminal
        // error still emits procedure tokens (DONEINPROC + RETURNSTATUS +
        // RETURNVALUE @handle + DONEPROC(DONE_ERROR)).
        let mut second_set_err = QueryResponse::new(Vec::new(), Vec::new());
        second_set_err.terminal_error = Some(TerminalError::new(8134, 16, "Divide by zero."));
        registry.register_result_sets(
            "SELECT 1; SELECT 1/0",
            vec![
                ResultSetResponse::new(rows("a", 1), Vec::new()),
                ResultSetResponse::new(second_set_err, Vec::new()),
            ],
        );
        let partial = plans
            .answer(&prepexec_body("SELECT 1; SELECT 1/0"), &registry)
            .unwrap();
        let partial_reg = registry.get("SELECT 1; SELECT 1/0").unwrap();
        let partial_following = registry.following_result_sets("SELECT 1; SELECT 1/0");
        assert_eq!(
            partial.response,
            build_procedure_results(partial_reg, &[], partial_following, &[], Some(2))
        );
        let doneproc_err = [0xFE, 0x02, 0x00, 0xE0, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(payload(&partial.response).ends_with(&doneproc_err));

        // Variant: sp_execute on a handle whose registered query later fails
        // with a first-set terminal error emits procedure completion tokens.
        let mut late_fail = rows("a", 1);
        late_fail.terminal_error = Some(TerminalError::new(208, 16, "Object dropped."));
        registry.register("SELECT 1", late_fail);
        let exec_failed = plans
            .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
            .unwrap();
        assert_eq!(
            exec_failed.response,
            build_procedure_results(registry.get("SELECT 1").unwrap(), &[], &[], &[], None)
        );
        assert!(payload(&exec_failed.response).ends_with(&tail));
    }

    /// `sp_prepexec` parses its third `@stmt` parameter and looks it up
    /// exactly: the default `SELECT 1` must not match unregistered `SELECT 10`
    /// or bind a handle to it, and with both registered, each prepare and each
    /// later `sp_execute` returns its own rows regardless of `HashMap` order.
    #[test]
    fn prepexec_matches_overlapping_and_unregistered_statements_exactly() {
        // Default registry already has "SELECT 1": unregistered "SELECT 10"
        // must not match it or allocate a handle.
        let default_registry = QueryRegistry::new();
        let mut plans = PreparedPlans::default();
        let unmatched = plans
            .answer(&prepexec_body("SELECT 10"), &default_registry)
            .unwrap();
        assert_eq!(unmatched.response, build_done_response());
        let no_handle = plans
            .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &default_registry)
            .unwrap();
        assert_eq!(no_handle.response, build_done_response());

        // Repeat across fresh registries so randomized HashMap iteration order
        // cannot hide a substring-order race between "SELECT 1" and "SELECT 10".
        for attempt in 0..20 {
            let mut registry = QueryRegistry::new();
            registry.register("SELECT 1", rows("a", 1));
            registry.register("SELECT 10", rows("b", 10));
            let one = registry.get("SELECT 1").unwrap();
            let ten = registry.get("SELECT 10").unwrap();
            let mut plans = PreparedPlans::default();

            let prep_ten = plans
                .answer(&prepexec_body("SELECT 10"), &registry)
                .unwrap();
            assert_eq!(
                prep_ten.response,
                build_procedure_results(ten, &[], &[], &[], Some(1)),
                "attempt {attempt}: sp_prepexec SELECT 10"
            );
            let prep_one = plans.answer(&prepexec_body("select 1"), &registry).unwrap();
            assert_eq!(
                prep_one.response,
                build_procedure_results(one, &[], &[], &[], Some(2)),
                "attempt {attempt}: sp_prepexec select 1 (case-insensitive)"
            );
            let exec_ten = plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap();
            assert_eq!(
                exec_ten.response,
                build_procedure_results(ten, &[], &[], &[], None),
                "attempt {attempt}: sp_execute handle 1 (SELECT 10)"
            );
            let exec_one = plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(2)), &registry)
                .unwrap();
            assert_eq!(
                exec_one.response,
                build_procedure_results(one, &[], &[], &[], None),
                "attempt {attempt}: sp_execute handle 2 (SELECT 1)"
            );
        }
    }

    #[test]
    fn sp_prepare_returns_columns_without_rows_for_omitted_or_one() {
        let registry = QueryRegistry::new();
        let params = stmt_params(SP_PREPARE, "SELECT 1");
        let mut named = param_prefix("@options", 0);
        named.extend_from_slice(&[0x38, 1, 0, 0, 0]); // INT4
        let mut default_one = int_param(1);
        default_one[1] = 0x02; // LocalDB 17.0.4025.3 uses the encoded option even with fDefaultValue.
        for option in [vec![], int_param(1), named, default_one] {
            let request = [&params[..], &option].concat();
            for body in [
                rpc_body(11, &request),
                named_rpc_body("[sys].[sp_prepare]", &request),
            ] {
                let mut plans = PreparedPlans::default();
                let prepared = plans.answer(&body, &registry).unwrap();
                assert_prepare_columns(payload(&prepared.response), "", "", 1);
                let run = plans
                    .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                    .unwrap();
                assert_eq!(&payload(&run.response)[12..18], &[0xd1, 4, 1, 0, 0, 0]);
            }
        }
    }

    #[test]
    fn sp_prepare_echoes_output_name_on_success_and_null_handle_on_error() {
        let registry = QueryRegistry::new();
        let mut plans = PreparedPlans::default();
        let mut params = null_int_param("@out", 1);
        params.extend_from_slice(&nvarchar_param("@params", None));
        params.extend_from_slice(&nvarchar_param("@stmt", Some("SELECT 1")));
        let mut body = named_rpc_body("sp_prepare", &params);
        let success = plans.answer(&body, &registry).unwrap();
        assert_prepare_columns(payload(&success.response), "", "@out", 1);
        body.extend_from_slice(&int_param(0));
        let error = plans.answer(&body, &registry).unwrap();
        assert_prepare_option_error(payload(&error.response), "@out");
    }

    /// LocalDB capture in docs/protocols/spec-ambiguities.md (MS-TDS 2.2.6.6),
    /// with the mock's nullable INTN and NVARCHAR(4000) column definitions.
    #[test]
    fn sp_prepare_describes_both_registered_columns_without_rows() {
        let sql = "SELECT 1 AS a, N'x' AS b";
        let mut registry = QueryRegistry::new();
        registry.register(
            sql,
            QueryResponse::new(
                vec![
                    ColumnDefinition::new("a", SqlDataType::Int),
                    ColumnDefinition::new("b", SqlDataType::NVarChar),
                ],
                vec![Row::new(vec![
                    ColumnValue::Int(1),
                    ColumnValue::NVarChar("x".into()),
                ])],
            ),
        );
        for option in [vec![], int_param(1)] {
            let mut params = null_int_param("", 1);
            params.extend(nvarchar_param("", None));
            params.extend(nvarchar_param("", Some(sql)));
            params.extend(option);
            let answer = PreparedPlans::default()
                .answer(&rpc_body(11, &params), &registry)
                .unwrap();
            assert_eq!(
                payload(&answer.response),
                &[
                    0x81, 2, 0, 0, 0, 0, 0, 1, 0, 0x26, 4, 1, b'a', 0, 0, 0, 0, 0, 1, 0, 0xe7,
                    0x40, 0x1f, 9, 4, 0xd0, 0, 0x34, 1, b'b', 0, 0xff, 0x11, 0, 0xc1, 0, 0, 0, 0,
                    0, 0, 0, 0, 0, 0x79, 0, 0, 0, 0, 0xac, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0x26, 4,
                    4, 1, 0, 0, 0, 0xfe, 0, 0, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ]
            );
        }
    }

    /// LocalDB 17.0.4025.3: the output check precedes option validation and statement lookup.
    #[test]
    fn sp_prepare_rejects_by_value_before_lookup_or_handle_allocation() {
        let registry = QueryRegistry::new();
        let mut plans = PreparedPlans::default();
        // A missing statement isn't a by-value error. The mock treats it as a lookup miss.
        let incomplete = [null_int_param("", 0), nvarchar_param("", None)].concat();
        let miss = plans.answer(&rpc_body(11, &incomplete), &registry).unwrap();
        assert_eq!(
            payload(&miss.response),
            &[0xfd, 0, 0, 0xc1, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        for stmt in [
            nvarchar_param("", Some("SELECT 1")),
            nvarchar_param("", None),
            int_param(1),
        ] {
            let mut params = null_int_param("", 0);
            params.extend(nvarchar_param("", None));
            params.extend(stmt);
            for option in [vec![], int_param(0)] {
                let request = [&params[..], &option].concat();
                for body in [
                    rpc_body(11, &request),
                    named_rpc_body("sp_prepare", &request),
                ] {
                    let rejected = plans.answer(&body, &registry).unwrap();
                    let tokens = payload(&rejected.response);
                    assert_eq!(tokens[0], 0xaa);
                    assert_eq!(&tokens[3..9], &[0x4f, 2, 0, 0, 52, 16]);
                    let message = utf16le(
                        "sp_prepare: The formal parameter \"@handle\" was defined as OUTPUT, \
                        but the actual parameter was not declared as OUTPUT.",
                    );
                    let end = 3 + usize::from(u16::from_le_bytes([tokens[1], tokens[2]]));
                    assert_eq!(
                        usize::from(u16::from_le_bytes([tokens[9], tokens[10]])) * 2,
                        message.len()
                    );
                    assert_eq!(&tokens[11..end - 6], message);
                    assert_eq!(
                        &tokens[end..],
                        &[0xfe, 2, 0, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
                    );
                }
            }
        }
        let next = plans
            .answer(&stmt_rpc_body(11, "SELECT 1"), &registry)
            .unwrap();
        assert_prepare_columns(payload(&next.response), "", "", 1);
    }

    #[test]
    fn sp_prepare_skips_metadata_for_empty_or_multiple_result_sets() {
        let mut registry = QueryRegistry::new();
        registry.register("SET NOCOUNT ON", QueryResponse::new(vec![], vec![]));
        registry.register_result_sets(
            "SELECT 1 AS a; SELECT 2 AS b",
            vec![
                ResultSetResponse::new(rows("a", 1), vec![]),
                ResultSetResponse::new(rows("b", 2), vec![]),
            ],
        );
        // LocalDB 17.0.4025.3 returned 8182 for two SELECTs (docs/protocols/spec-ambiguities.md).
        for (sql, status) in [
            ("SET NOCOUNT ON", [0, 0]),
            ("SELECT 1 AS a; SELECT 2 AS b", [0xf6, 0x1f]),
        ] {
            for option in [vec![], int_param(1)] {
                let mut body = stmt_rpc_body(SP_PREPARE, sql);
                body.extend_from_slice(&option);
                let answer = PreparedPlans::default().answer(&body, &registry).unwrap();
                // Mock simplifications for these shapes are listed in docs/protocols/spec-ambiguities.md.
                assert_eq!(
                    payload(&answer.response),
                    &[
                        0x79, status[0], status[1], 0, 0, 0xac, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0x26,
                        4, 4, 1, 0, 0, 0, 0xfe, 0, 0, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    ],
                    "{sql}"
                );
            }
        }
    }

    #[test]
    fn sp_prepare_invalid_options_return_214_after_validation_without_mutating_handles() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT @p", rows("a", 2));
        let mut plans = PreparedPlans::default();

        // sp_prepexec's fourth argument is a user value. Keep its handle live.
        let mut execute = null_int_param("", 0x01);
        execute.extend_from_slice(&nvarchar_max_param("", Some("@p int")));
        execute.extend_from_slice(&nvarchar_max_param("", Some("SELECT @p")));
        execute.extend_from_slice(&int_param(2));
        let answer = plans
            .answer(&rpc_body(SP_PREPEXEC, &execute), &registry)
            .unwrap();
        assert_eq!(payload(&answer.response)[0], 0x81);

        let params = stmt_params(SP_PREPARE, "SELECT 1");
        let mut default_zero = int_param(0);
        default_zero[1] = 0x02;
        for option in [
            int_param(0),
            int_param(2),
            int_param(3),
            null_int_param("", 0),
            null_int_param("", 0x02),
            default_zero,
            nvarchar_param("@options", Some("1")),
            vec![0, 0, 0x30, 1],                      // tinyint
            vec![0, 0, 0x34, 1, 0],                   // smallint
            vec![0, 0, 0x7f, 1, 0, 0, 0, 0, 0, 0, 0], // bigint
        ] {
            let request = [&params[..], &option].concat();
            for mut body in [
                rpc_body(11, &request),
                named_rpc_body("[sys].[sp_prepare]", &request),
            ] {
                let rejected = plans.answer(&body, &registry).unwrap();
                assert_prepare_option_error(payload(&rejected.response), "");
                body.push(0xFE); // MS-TDS 2.2.6.6: NoExecFlag suppresses the procedure.
                let suppressed = plans.answer(&body, &registry).unwrap();
                let error = payload(&suppressed.response);
                assert_eq!(error[0], 0xAA);
                assert_eq!(&error[3..7], &590u32.to_le_bytes());
                assert_eq!(error[7], 1);
                body.push(0xFF); // truncated NameLenProcID of the following RPC
                assert!(matches!(
                    plans.answer(&body, &registry),
                    Err(ProtocolError::Protocol(_))
                ));
            }
        }

        let mut unregistered = stmt_rpc_body(SP_PREPARE, "SELECT 99");
        unregistered.extend_from_slice(&int_param(0));
        assert_prepare_option_error(
            payload(&plans.answer(&unregistered, &registry).unwrap().response),
            "",
        );
        unregistered.push(0); // truncated fifth parameter, not a procedure error
        assert!(matches!(
            plans.answer(&unregistered, &registry),
            Err(ProtocolError::Protocol(_))
        ));
        let run = rpc_body(SP_EXECUTE, &[int_param(1), int_param(2)].concat());
        assert_eq!(
            &payload(&plans.answer(&run, &registry).unwrap().response)[14..20],
            &[0xd1, 4, 2, 0, 0, 0]
        );

        let next = plans.answer(&rpc_body(11, &params), &registry).unwrap();
        assert_prepare_columns(payload(&next.response), "", "", 2);
    }

    /// `sp_prepare` describes the result without rows. Handles round-trip
    /// through `sp_execute` and `sp_unprepare` across both RPC encodings.
    #[test]
    fn sp_prepare_allocates_handle_without_rows_and_round_trips_with_execute_and_unprepare() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        registry.register("SELECT 10", rows("b", 10));
        let failing = QueryResponse::error_only(TerminalError::new(208, 16, "Invalid object name"));
        registry.register("SELECT BAD", failing);
        let one = registry.get("SELECT 1").unwrap();
        let ten = registry.get("SELECT 10").unwrap();
        let bad = registry.get("SELECT BAD").unwrap();
        let mut plans = PreparedPlans::default();

        // 1. Named "sp_prepare" (as mssql-rs::PreparedStatement calls it) with
        //    fByRefValue allocates handle 1 and describes the column without rows.
        let prep1 = plans
            .answer(
                &named_rpc_body("sp_prepare", &stmt_params(SP_PREPARE, "SELECT 10")),
                &registry,
            )
            .unwrap();
        assert_eq!(
            prep1.call,
            Some(RpcProcCall {
                proc_id: SP_PREPARE,
                first_int: None,
            })
        );
        assert_prepare_columns(payload(&prep1.response), "b", "", 1);

        // Executing handle 1 returns the registered rows.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_procedure_results(ten, &[], &[], &[], None)
        );

        // 2. ProcID SP_PREPARE passing a live OUTPUT handle (1) frees handle 1
        //    and allocates handle 2 (measured on SQL Server 2025 LocalDB).
        let mut in_handle_params = vec![0, 0x01, INTN, 4, 4, 1, 0, 0, 0];
        in_handle_params.extend_from_slice(&nvarchar_max_param("", Some("")));
        in_handle_params.extend_from_slice(&nvarchar_max_param("", Some("SELECT 1")));
        let prep2 = plans
            .answer(&rpc_body(SP_PREPARE, &in_handle_params), &registry)
            .unwrap();
        assert_prepare_columns(payload(&prep2.response), "a", "", 2);
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "sp_prepare with a live OUTPUT handle must free handle 1"
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(2)), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], None)
        );

        // 2b. Incomplete (< 3 args), by-value (591), and NoExecFlag (590)
        //     sp_prepare calls keep live handle 2 intact.
        for incomplete in [
            vec![0, 0x01, INTN, 4, 4, 2, 0, 0, 0],
            [
                &[0, 0x01, INTN, 4, 4, 2, 0, 0, 0][..],
                &nvarchar_max_param("", Some("")),
            ]
            .concat(),
        ] {
            assert_eq!(
                plans
                    .answer(&rpc_body(SP_PREPARE, &incomplete), &registry)
                    .unwrap()
                    .response,
                build_done_response()
            );
        }
        let mut by_val = vec![0, 0x00, INTN, 4, 4, 2, 0, 0, 0];
        by_val.extend_from_slice(&nvarchar_max_param("", Some("")));
        by_val.extend_from_slice(&nvarchar_max_param("", Some("SELECT 10")));
        assert_eq!(
            &payload(
                &plans
                    .answer(&rpc_body(SP_PREPARE, &by_val), &registry)
                    .unwrap()
                    .response
            )[3..7],
            &591u32.to_le_bytes()
        );
        let mut no_exec = vec![0, 0x01, INTN, 4, 4, 2, 0, 0, 0];
        no_exec.extend_from_slice(&nvarchar_max_param("", Some("")));
        no_exec.extend_from_slice(&nvarchar_max_param("", Some("SELECT 10")));
        let mut no_exec_body = rpc_body(SP_PREPARE, &no_exec);
        no_exec_body.push(RPC_NO_EXEC_FLAG);
        assert_eq!(
            &payload(&plans.answer(&no_exec_body, &registry).unwrap().response)[3..7],
            &590u32.to_le_bytes()
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(2)), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], None),
            "handle 2 must survive incomplete, by-value, and NoExecFlag sp_prepare"
        );

        // 2c. sp_prepare with live OUTPUT handle 2 and invalid @options = 0
        //     returns error 214 and still frees handle 2, as SQL Server 2025 does.
        let mut bad_opt = vec![0, 0x01, INTN, 4, 4, 2, 0, 0, 0];
        bad_opt.extend_from_slice(&nvarchar_max_param("", Some("")));
        bad_opt.extend_from_slice(&nvarchar_max_param("", Some("SELECT 10")));
        bad_opt.extend_from_slice(&int_param(0));
        assert_prepare_option_error(
            payload(
                &plans
                    .answer(&rpc_body(SP_PREPARE, &bad_opt), &registry)
                    .unwrap()
                    .response,
            ),
            "",
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(2)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "sp_prepare returning 214 must still free the live OUTPUT handle"
        );

        // 3. Prepare handle 3, then verify failing sp_prepare (terminal_error
        //    208) with live OUTPUT handle 3 frees handle 3 without allocating 4.
        let prep3 = plans
            .answer(&stmt_rpc_body(SP_PREPARE, "SELECT 10"), &registry)
            .unwrap();
        assert_prepare_columns(payload(&prep3.response), "b", "", 3);
        let mut bad_sql = vec![0, 0x01, INTN, 4, 4, 3, 0, 0, 0];
        bad_sql.extend_from_slice(&nvarchar_max_param("", Some("")));
        bad_sql.extend_from_slice(&nvarchar_max_param("", Some("SELECT BAD")));
        let prep_err = plans
            .answer(&rpc_body(SP_PREPARE, &bad_sql), &registry)
            .unwrap();
        assert_eq!(
            prep_err.response,
            build_procedure_results(bad, &[], &[], &[], None)
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(3)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "failing sp_prepare with live OUTPUT handle must free handle 3"
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(4)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "failing sp_prepare must not allocate handle 4"
        );

        // 4. Fresh NULL-handle prepares allocate handles 4 and 5, and
        //    sp_unprepare frees both.
        let prep4 = plans
            .answer(&stmt_rpc_body(SP_PREPARE, "SELECT 1"), &registry)
            .unwrap();
        assert_prepare_columns(payload(&prep4.response), "a", "", 4);
        let prep5 = plans
            .answer(&stmt_rpc_body(SP_PREPARE, "SELECT 10"), &registry)
            .unwrap();
        assert_prepare_columns(payload(&prep5.response), "b", "", 5);
        for h in [4, 5] {
            assert_eq!(
                plans
                    .answer(&rpc_body(SP_UNPREPARE, &int_param(h)), &registry)
                    .unwrap()
                    .response,
                build_procedure_done_response()
            );
            assert_eq!(
                plans
                    .answer(&rpc_body(SP_EXECUTE, &int_param(h)), &registry)
                    .unwrap()
                    .response,
                build_done_response()
            );
        }
    }

    /// Server-cursor system procedures (`sp_cursor*`, `ProcID 1..=9`) and
    /// `sp_prepexecrpc` (`ProcID 14`) are not implemented by the mock: valid
    /// calls (by `ProcID` or name) return `ProtocolError::UnsupportedByMock`
    /// rather than fabricating rows, while malformed wire framing still fails
    /// as `ProtocolError::Protocol`.
    #[test]
    fn unimplemented_cursor_and_prepexecrpc_procs_return_unsupported_by_mock() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        let mut plans = PreparedPlans::default();

        let unsupported: [(u16, &str, Vec<u8>); 10] = [
            (SP_CURSOR, "sp_cursor", int_param(1)),
            (SP_CURSOROPEN, "sp_cursoropen", stmt_params(2, "SELECT 1")),
            (
                SP_CURSORPREPARE,
                "sys.sp_cursorprepare",
                stmt_params(3, "SELECT 1"),
            ),
            (
                SP_CURSOREXECUTE,
                "sp_cursorexecute",
                [int_param(1), nvarchar_param("@v", Some("SELECT 1"))].concat(),
            ),
            (
                SP_CURSORPREPEXEC,
                "dbo.sp_cursorprepexec",
                stmt_params(5, "SELECT 1"),
            ),
            (SP_CURSORUNPREPARE, "sp_cursorunprepare", int_param(1)),
            (SP_CURSORFETCH, "sp_cursorfetch", int_param(1)),
            (SP_CURSOROPTION, "sp_cursoroption", int_param(1)),
            (SP_CURSORCLOSE, "sp_cursorclose", int_param(1)),
            (SP_PREPEXECRPC, "dbo.sp_prepexecrpc", int_param(1)),
        ];
        for (proc_id, name, params) in unsupported {
            assert!(
                matches!(
                    plans.answer(&rpc_body(proc_id, &params), &registry),
                    Err(ProtocolError::UnsupportedByMock(_))
                ),
                "ProcID {proc_id} must return UnsupportedByMock"
            );
            assert!(
                matches!(
                    plans.answer(&named_rpc_body(name, &params), &registry),
                    Err(ProtocolError::UnsupportedByMock(_))
                ),
                "named {name} must return UnsupportedByMock"
            );
            // Truncated parameter on the same unsupported proc still returns ProtocolError::Protocol.
            assert!(
                matches!(
                    plans.answer(&rpc_body(proc_id, &[0]), &registry),
                    Err(ProtocolError::Protocol(_))
                ),
                "malformed ProcID {proc_id} must return Protocol"
            );
        }
    }

    /// Every implemented statement-carrying system RPC (`sp_executesql`,
    /// `sp_prepare`, `sp_prepexec`) parses its `@stmt` parameter for an exact
    /// lookup, so default `SELECT 1` never shadows unregistered `SELECT 10` and
    /// overlapping registrations always resolve deterministically.
    #[test]
    fn every_statement_carrying_system_rpc_matches_stmt_exactly() {
        for proc_id in [SP_EXECUTESQL, SP_PREPARE, SP_PREPEXEC] {
            let default_registry = QueryRegistry::new();
            let mut plans = PreparedPlans::default();
            let unmatched = plans
                .answer(&stmt_rpc_body(proc_id, "SELECT 10"), &default_registry)
                .unwrap();
            assert_eq!(
                unmatched.response,
                build_done_response(),
                "ProcID {proc_id}: unregistered SELECT 10 shadowed by default SELECT 1"
            );

            for attempt in 0..10 {
                let mut registry = QueryRegistry::new();
                registry.register("SELECT 1", rows("a", 1));
                registry.register("SELECT 10", rows("b", 10));
                let one = registry.get("SELECT 1").unwrap();
                let ten = registry.get("SELECT 10").unwrap();
                let mut plans = PreparedPlans::default();
                let expected = |r: &QueryResponse, handle| match proc_id {
                    SP_PREPARE => build_procedure_prepare_response(&r.columns, 0, &[0], handle),
                    SP_PREPEXEC => build_procedure_results(r, &[], &[], &[], Some(handle)),
                    _ => build_procedure_results(r, &[], &[], &[], None),
                };
                assert_eq!(
                    plans
                        .answer(&stmt_rpc_body(proc_id, "SELECT 10"), &registry)
                        .unwrap()
                        .response,
                    expected(ten, 1),
                    "ProcID {proc_id} attempt {attempt}: SELECT 10"
                );
                assert_eq!(
                    plans
                        .answer(&stmt_rpc_body(proc_id, "select 1"), &registry)
                        .unwrap()
                        .response,
                    expected(one, 2),
                    "ProcID {proc_id} attempt {attempt}: select 1"
                );
            }
        }
    }

    /// A registered query appearing inside a user parameter or `@params`
    /// declaration must not match an unregistered statement, nor match an
    /// unknown/freed `sp_execute` or `sp_unprepare` handle.
    #[test]
    fn user_parameters_and_unknown_handles_do_not_match_registered_queries() {
        let registry = QueryRegistry::new(); // has default "SELECT 1"
        let mut plans = PreparedPlans::default();

        // sp_prepexec with unregistered @stmt and user parameter containing "SELECT 1".
        let mut prep_params = null_int_param("@handle", 0x01);
        prep_params.extend_from_slice(&nvarchar_max_param("@params", Some("@P1 nvarchar(20)")));
        prep_params.extend_from_slice(&nvarchar_max_param("@stmt", Some("SELECT @P1")));
        prep_params.extend_from_slice(&nvarchar_param("@P1", Some("SELECT 1")));
        assert_eq!(
            plans
                .answer(&rpc_body(SP_PREPEXEC, &prep_params), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "sp_prepexec user param poisoned lookup"
        );
        // No handle was issued.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_done_response()
        );

        // sp_executesql with unregistered @stmt and user param containing "SELECT 1".
        let mut execsql_params = nvarchar_max_param("", Some("SELECT @P1"));
        execsql_params.extend_from_slice(&nvarchar_max_param("", Some("@P1 nvarchar(20)")));
        execsql_params.extend_from_slice(&nvarchar_param("@P1", Some("SELECT 1")));
        assert_eq!(
            plans
                .answer(&rpc_body(10, &execsql_params), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "sp_executesql user param poisoned lookup"
        );

        // sp_execute and sp_unprepare with unknown handle + string param containing "SELECT 1".
        for proc_id in [SP_EXECUTE, SP_UNPREPARE] {
            let mut params = int_param(99);
            params.extend_from_slice(&nvarchar_param("@P1", Some("SELECT 1")));
            assert_eq!(
                plans
                    .answer(&rpc_body(proc_id, &params), &registry)
                    .unwrap()
                    .response,
                build_done_response(),
                "ProcID {proc_id} unknown handle poisoned by param"
            );
        }
    }

    fn named_rpc_body(proc_name: &str, params: &[u8]) -> Vec<u8> {
        let mut body = vec![22, 0, 0, 0, 18, 0, 0, 0, 2, 0];
        body.extend_from_slice(&[0; 8]);
        body.extend_from_slice(&[1, 0, 0, 0]);
        let units: Vec<u16> = proc_name.encode_utf16().collect();
        body.extend_from_slice(&u16::try_from(units.len()).unwrap().to_le_bytes());
        for unit in units {
            body.extend_from_slice(&unit.to_le_bytes());
        }
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(params);
        body
    }

    /// `sp_prepexec` decodes every MS-TDS 2.2.5.4 integer and Unicode-string
    /// parameter form for `@handle`, `@params` and `@stmt` (including known-
    /// length multi-chunk PLP, exact `len == max_len`, `max_len == 8000`, and
    /// all valid `INTN` widths 1/2/4/8), answers valid non-matching forms
    /// (NULL, encrypted, non-text, or missing `@stmt`) with a lone DONE, and
    /// rejects malformed metadata or wire encodings with `Err(ProtocolError)`
    /// without issuing a handle or falling back to substring scan.
    #[test]
    fn prepexec_decodes_every_handle_and_string_parameter_encoding() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        registry.register("SELECT 10", rows("b", 10));
        let ten = registry.get("SELECT 10").unwrap();

        let plp_known_multichunk = |sql: &str| {
            let bytes = utf16le(sql);
            let mut param = param_prefix("@stmt", 0);
            param.extend_from_slice(&[NVARCHAR, 0xFF, 0xFF]);
            param.extend_from_slice(&COLLATION);
            param.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            // Split on an odd byte boundary to prove chunks are reassembled before UTF-16 decode.
            let (first, second) = bytes.split_at(3);
            param.extend_from_slice(&u32::try_from(first.len()).unwrap().to_le_bytes());
            param.extend_from_slice(first);
            param.extend_from_slice(&u32::try_from(second.len()).unwrap().to_le_bytes());
            param.extend_from_slice(second);
            param.extend_from_slice(&0u32.to_le_bytes());
            param
        };
        let ushort_with_max = |type_id: u8, max_len: u16, text: Option<&str>| {
            let mut param = param_prefix("", 0);
            param.push(type_id);
            param.extend_from_slice(&max_len.to_le_bytes());
            param.extend_from_slice(&COLLATION);
            match text {
                None => param.extend_from_slice(&u16::MAX.to_le_bytes()),
                Some(sql) => {
                    let bytes = utf16le(sql);
                    param.extend_from_slice(&u16::try_from(bytes.len()).unwrap().to_le_bytes());
                    param.extend_from_slice(&bytes);
                }
            }
            param
        };
        let exact_ushort = |type_id: u8, sql: &str| {
            let len = u16::try_from(utf16le(sql).len()).unwrap();
            ushort_with_max(type_id, len, Some(sql))
        };
        let ntext_with_max = |max_len: u32, text: Option<&str>| {
            let mut param = param_prefix("", 0);
            param.push(NTEXT);
            param.extend_from_slice(&max_len.to_le_bytes());
            param.extend_from_slice(&COLLATION);
            match text {
                None => param.extend_from_slice(&u32::MAX.to_le_bytes()),
                Some(sql) => {
                    let bytes = utf16le(sql);
                    param.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
                    param.extend_from_slice(&bytes);
                }
            }
            param
        };
        let mut piggybacked_intn = int_param(5);
        piggybacked_intn[1] = BY_REF_VALUE_FLAG;
        let int4_handle = vec![0, BY_REF_VALUE_FLAG, INT4, 7, 0, 0, 0];

        let valid_cases = [
            (
                "piggybacked INTN handle + PLP_NULL params + known multi-chunk PLP stmt",
                piggybacked_intn,
                nvarchar_max_param("@params", None),
                plp_known_multichunk("SELECT 10"),
            ),
            (
                "INT4 handle + inline NVARCHAR params + exact-max inline NVARCHAR stmt",
                int4_handle,
                nvarchar_param("", Some("@P1 int")),
                exact_ushort(NVARCHAR, "SELECT 10"),
            ),
            (
                "named NULL INTN handle + inline NVARCHAR NULL params + exact-max NCHAR stmt",
                null_int_param("@handle", 0x01),
                nvarchar_param("", None),
                exact_ushort(NCHAR, "SELECT 10"),
            ),
            (
                "NULL handle + NCHAR NULL params + NTEXT stmt",
                null_int_param("", 0x01),
                nchar_param("", None),
                ntext_param("@stmt", Some("SELECT 10")),
            ),
            (
                "NULL handle + NTEXT NULL params + NTEXT stmt at 2GB max_len",
                null_int_param("", 0x01),
                ntext_param("", None),
                ntext_with_max(MAX_LONG_LOB_BYTES, Some("SELECT 10")),
            ),
            (
                "NULL handle + non-empty NCHAR params + inline NVARCHAR(4000) stmt",
                null_int_param("", 0x01),
                nchar_param("", Some("@P1 int")),
                ushort_with_max(NVARCHAR, MAX_BOUNDED_STRING_BYTES, Some("SELECT 10")),
            ),
            (
                "NULL handle + non-empty NTEXT params + inline NCHAR(4000) stmt",
                null_int_param("", 0x01),
                ntext_param("", Some("@P1 int")),
                ushort_with_max(NCHAR, MAX_BOUNDED_STRING_BYTES, Some("SELECT 10")),
            ),
            (
                "INTN(1) handle + empty PLP params + PLP stmt",
                vec![0, 0x01, INTN, 1, 1, 9],
                nvarchar_max_param("", Some("")),
                nvarchar_max_param("", Some("SELECT 10")),
            ),
            (
                "INTN(2) handle + empty PLP params + PLP stmt",
                vec![0, 0x01, INTN, 2, 2, 9, 0],
                nvarchar_max_param("", Some("")),
                nvarchar_max_param("", Some("SELECT 10")),
            ),
            (
                "INTN(8) handle + empty PLP params + PLP stmt",
                vec![0, 0x01, INTN, 8, 8, 9, 0, 0, 0, 0, 0, 0, 0],
                nvarchar_max_param("", Some("")),
                nvarchar_max_param("", Some("SELECT 10")),
            ),
            (
                "NULL INTN(8) handle + empty PLP params + PLP stmt",
                vec![0, 0x01, INTN, 8, 0],
                nvarchar_max_param("", Some("")),
                nvarchar_max_param("", Some("SELECT 10")),
            ),
        ];

        let mut plans = PreparedPlans::default();
        let valid_count = i32::try_from(valid_cases.len()).unwrap();
        let named = [&[7][..], &utf16le("@handle")].concat();
        for (i, (case, handle_p, params_p, stmt_p)) in valid_cases.into_iter().enumerate() {
            let name = if handle_p[0] == 0 { &[0][..] } else { &named };
            let mut body_params = handle_p;
            body_params.extend_from_slice(&params_p);
            body_params.extend_from_slice(&stmt_p);
            let answer = plans
                .answer(&rpc_body(SP_PREPEXEC, &body_params), &registry)
                .unwrap();
            let expected_handle = i32::try_from(i + 1).unwrap();
            assert_eq!(
                answer.response,
                build_procedure_results_with_handle(
                    ten,
                    &[],
                    &[],
                    &[],
                    Some((name, expected_handle))
                ),
                "{case}"
            );
        }

        // Valid wire forms that carry no lookup statement return Ok(DONE)
        // without issuing a handle or falling back to trailing bytes.
        let mut encrypted_stmt = nvarchar_max_param("", Some("SELECT 1"));
        encrypted_stmt[1] = ENCRYPTED_FLAG;
        let lookup_miss_cases: [(&str, Vec<u8>); 5] = [
            ("PLP_NULL @stmt", nvarchar_max_param("", None)),
            ("inline NVARCHAR NULL @stmt", nvarchar_param("", None)),
            ("NCHAR NULL @stmt", nchar_param("", None)),
            ("NTEXT NULL @stmt", ntext_param("", None)),
            ("INTN @stmt (not text)", int_param(1)),
        ];
        for (case, non_text_stmt) in lookup_miss_cases {
            let mut body_params = null_int_param("", 0x01);
            body_params.extend_from_slice(&nvarchar_max_param("", Some("")));
            body_params.extend_from_slice(&non_text_stmt);
            body_params.extend_from_slice(&nvarchar_param("", Some("SELECT 1")));
            let answer = plans
                .answer(&rpc_body(SP_PREPEXEC, &body_params), &registry)
                .unwrap();
            assert_eq!(answer.response, build_done_response(), "{case}");
        }
        let mut missing_stmt = null_int_param("", 0x01);
        missing_stmt.extend_from_slice(&nvarchar_max_param("", Some("SELECT 1")));
        assert_eq!(
            plans
                .answer(&rpc_body(SP_PREPEXEC, &missing_stmt), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "missing @stmt with SELECT 1 inside @params"
        );

        // Malformed wire encodings return Err(ProtocolError) — distinct from
        // valid lookup misses — even when valid "SELECT 1" bytes follow.
        let over_max_ushort = |type_id: u8| ushort_with_max(type_id, 4, Some("SELECT 1"));
        let over_max_ntext = ntext_with_max(4, Some("SELECT 1"));
        let mismatched_plp = {
            let bytes = utf16le("SELECT 1");
            let mut p = param_prefix("", 0);
            p.extend_from_slice(&[NVARCHAR, 0xFF, 0xFF]);
            p.extend_from_slice(&COLLATION);
            p.extend_from_slice(&((bytes.len() + 2) as u64).to_le_bytes());
            p.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
            p.extend_from_slice(&bytes);
            p.extend_from_slice(&0u32.to_le_bytes());
            p
        };
        let unterminated_plp = {
            let bytes = utf16le("SELECT 1");
            let mut p = param_prefix("", 0);
            p.extend_from_slice(&[NVARCHAR, 0xFF, 0xFF]);
            p.extend_from_slice(&COLLATION);
            p.extend_from_slice(&(u64::MAX - 1).to_le_bytes());
            p.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
            p.extend_from_slice(&bytes);
            p
        };
        let odd_utf16 = {
            let mut p = param_prefix("", 0);
            p.push(NVARCHAR);
            p.extend_from_slice(&8000u16.to_le_bytes());
            p.extend_from_slice(&COLLATION);
            p.extend_from_slice(&3u16.to_le_bytes());
            p.extend_from_slice(&[b'S', 0, b'E']);
            p
        };
        let unpaired_surrogate = {
            let mut p = param_prefix("", 0);
            p.push(NVARCHAR);
            p.extend_from_slice(&8000u16.to_le_bytes());
            p.extend_from_slice(&COLLATION);
            p.extend_from_slice(&2u16.to_le_bytes());
            p.extend_from_slice(&0xD800u16.to_le_bytes());
            p
        };

        let malformed_stmt_cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "NVARCHAR max_len > 8000 with text",
                ushort_with_max(NVARCHAR, MAX_BOUNDED_STRING_BYTES + 2, Some("SELECT 1")),
            ),
            (
                "NVARCHAR max_len > 8000 with NULL",
                ushort_with_max(NVARCHAR, MAX_BOUNDED_STRING_BYTES + 2, None),
            ),
            (
                "NVARCHAR max_len = 0xFFFE",
                ushort_with_max(NVARCHAR, u16::MAX - 1, Some("SELECT 1")),
            ),
            (
                "NVARCHAR odd max_len",
                ushort_with_max(NVARCHAR, 17, Some("SELECT 1")),
            ),
            (
                "NCHAR max_len > 8000 with text",
                ushort_with_max(NCHAR, MAX_BOUNDED_STRING_BYTES + 2, Some("SELECT 1")),
            ),
            (
                "NCHAR max_len > 8000 with NULL",
                ushort_with_max(NCHAR, MAX_BOUNDED_STRING_BYTES + 2, None),
            ),
            (
                "NCHAR max_len = 0xFFFF (no PLP form)",
                ushort_with_max(NCHAR, u16::MAX, Some("SELECT 1")),
            ),
            (
                "NCHAR odd max_len",
                ushort_with_max(NCHAR, 8001, Some("SELECT 1")),
            ),
            (
                "NTEXT max_len > 2GB with text",
                ntext_with_max(MAX_LONG_LOB_BYTES + 1, Some("SELECT 1")),
            ),
            (
                "NTEXT max_len > 2GB with NULL",
                ntext_with_max(MAX_LONG_LOB_BYTES + 1, None),
            ),
            ("unnegotiated fEncrypted @stmt", encrypted_stmt),
            ("NVARCHAR len > max_len", over_max_ushort(NVARCHAR)),
            ("NCHAR len > max_len", over_max_ushort(NCHAR)),
            ("NTEXT len > max_len", over_max_ntext),
            ("PLP total_len mismatch", mismatched_plp),
            ("PLP missing terminator", unterminated_plp),
            ("odd UTF-16 byte length", odd_utf16),
            ("unpaired UTF-16 surrogate", unpaired_surrogate),
            ("unknown parameter type_id", vec![0, 0, 0x99, 0]),
            (
                "INTN max_len = 3, len = 3 in @stmt",
                vec![0, 0, INTN, 3, 3, 1, 2, 3],
            ),
            (
                "INTN max_len = 4, len = 3 in @stmt",
                vec![0, 0, INTN, 4, 3, 1, 2, 3],
            ),
        ];
        for (case, bad_stmt) in malformed_stmt_cases {
            let mut body_params = null_int_param("", 0x01);
            body_params.extend_from_slice(&nvarchar_max_param("", Some("")));
            body_params.extend_from_slice(&bad_stmt);
            body_params.extend_from_slice(&nvarchar_param("", Some("SELECT 1")));
            let err = plans
                .answer(&rpc_body(SP_PREPEXEC, &body_params), &registry)
                .unwrap_err();
            assert!(
                matches!(err, ProtocolError::Protocol(_)),
                "{case}: expected ProtocolError::Protocol, got {err:?}"
            );
        }

        // Truncated/malformed metadata or values on unimplemented RPC types
        // (and valid unimplemented types followed by malformed trailing bytes)
        // must fail as ProtocolError::Protocol, never UnsupportedByMock.
        for (case, bad_param) in [
            ("truncated unnamed UDT (00 00 F0)", vec![0, 0, 0xF0]),
            (
                "UDT with empty type_name",
                vec![
                    0, 0, 0xF0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                ],
            ),
            (
                "UDT with truncated PLP body",
                vec![0, 0, 0xF0, 0, 0, 1, b't', 0, 0xFF, 0xFF],
            ),
            ("truncated unnamed TVP (00 00 F3)", vec![0, 0, 0xF3]),
            (
                "TVP NULL missing row terminator",
                vec![0, 0, 0xF3, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0x00],
            ),
            ("truncated SSVARIANT (00 00 62)", vec![0, 0, 0x62, 0x49]),
            (
                "SSVARIANT INT4 missing 4-byte value (02 00 00 00 38 00)",
                vec![0, 0, 0x62, 0x49, 0x1F, 0, 0, 0x02, 0, 0, 0, 0x38, 0x00],
            ),
            (
                "SSVARIANT DECIMALN invalid sign byte 0x02 (MS-TDS 2.2.5.5.1.6)",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 9, 0, 0, 0, 0x6A, 2, 9, 2, 0x02, 1, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANT NUMERICN invalid sign byte 0xFF (MS-TDS 2.2.5.5.1.6)",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 9, 0, 0, 0, 0x6C, 2, 9, 2, 0xFF, 1, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANT DECIMALN missing inner value (only the outer variant can be NULL)",
                vec![0, 0, 0x62, 0x49, 0x1F, 0, 0, 4, 0, 0, 0, 0x6A, 2, 10, 2],
            ),
            (
                "SSVARIANT DECIMALN zero precision",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 9, 0, 0, 0, 0x6A, 2, 0, 0, 1, 0, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANT DECIMALN extra property byte",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 10, 0, 0, 0, 0x6A, 3, 10, 2, 0, 1, 0, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANT DECIMALN missing scale",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 8, 0, 0, 0, 0x6A, 1, 10, 1, 0, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANT DECIMALN precision=10 with 6-byte payload (not a 4/8/12/16-byte magnitude)",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 10, 0, 0, 0, 0x6A, 2, 10, 2, 0x01, 1, 0, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANT DATETIMEOFFSETN offset +841 minutes (MS-TDS 2.2.5.5.1.8)",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 11, 0, 0, 0, 0x2B, 1, 0, 0, 0, 0, 0, 0, 0, 0x49,
                    0x03,
                ],
            ),
            (
                "SSVARIANT DATETIMEOFFSETN offset -841 minutes (MS-TDS 2.2.5.5.1.8)",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 11, 0, 0, 0, 0x2B, 1, 0, 0, 0, 0, 0, 0, 0, 0xB7,
                    0xFC,
                ],
            ),
            (
                "DATETIMEOFFSETN offset +841 minutes (MS-TDS 2.2.5.5.1.8)",
                vec![0, 0, 0x2B, 0, 8, 0, 0, 0, 0, 0, 0, 0x49, 0x03],
            ),
            (
                "TVP DATETIMEOFFSETN column offset +841 minutes (MS-TDS 2.2.5.5.1.8)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x00, 0x2B, 0, 0,    // DATETIMEOFFSETN(0)
                    0x00, // end optional metadata
                    0x01, 8, 0, 0, 0, 0, 0, 0, 0x49, 0x03, // TVP_ROW
                    0x00, // end rows
                ],
            ),
            (
                "SSVARIANT NUMERICN scale exceeds precision",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 13, 0, 0, 0, 0x6C, 2, 5, 6, 0x01, 1, 0, 0, 0, 0,
                    0, 0, 0,
                ],
            ),
            (
                "SSVARIANT BIGBINARY(4) unpadded 2-byte payload (fixed width requires data_len == max_bytes)",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 6, 0, 0, 0, BIGBINARY, 2, 4, 0, 0xAA, 0xBB,
                ],
            ),
            (
                "SSVARIANT BIGBINARY(0) zero max_bytes",
                vec![0, 0, 0x62, 0x49, 0x1F, 0, 0, 4, 0, 0, 0, BIGBINARY, 2, 0, 0],
            ),
            (
                "SSVARIANT BIGCHAR(4) unpadded 2-byte payload",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 11, 0, 0, 0, BIGCHAR, 7, 0x09, 0x04, 0xD0, 0x00,
                    0x34, 4, 0, b'a', b'b',
                ],
            ),
            (
                "SSVARIANT NCHAR(4) unpadded 2-byte payload",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 11, 0, 0, 0, NCHAR, 7, 0x09, 0x04, 0xD0, 0x00,
                    0x34, 8, 0, b'a', 0,
                ],
            ),
            (
                "DECIMALN invalid declared width with NULL value",
                vec![0, 0, 0x6A, 10, 10, 2, 0],
            ),
            (
                "NUMERICN scale exceeds precision with NULL value",
                vec![0, 0, 0x6C, 9, 10, 11, 0],
            ),
            (
                "DECIMALN non-variant invalid sign byte 0x02 (MS-TDS 2.2.5.5.1.6)",
                vec![0, 0, 0x6A, 5, 9, 2, 5, 0x02, 1, 0, 0, 0],
            ),
            (
                "DECIMALN value fits precision but exceeds declared maximum length",
                vec![
                    0, 0, 0x6A, 9, 10, 2, 13, 1, 123, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANT value length exceeds max_len",
                vec![0, 0, 0x62, 4, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            ),
            ("truncated VECTOR (00 00 F5)", vec![0, 0, 0xF5, 20]),
            (
                "VECTOR 8-byte all-zero payload (missing A9 01 header and elements)",
                vec![0, 0, 0xF5, 20, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            ),
            (
                "VECTOR valid header but truncated element stream (dims=3 with 8 bytes)",
                vec![
                    0, 0, 0xF5, 20, 0, 0, 16, 0, 0xA9, 0x01, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    0,
                ],
            ),
            (
                "TVP non-empty DbName (01 78 00 00 00 FF FF 00 00)",
                vec![0, 0, 0xF3, 1, b'x', 0, 0, 0, 0xFF, 0xFF, 0x00, 0x00],
            ),
            (
                "TVP non-empty column ColName (01 78 00)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 0x01, 0x00, INTN, 4, 1, b'x',
                    0, 0x00, 0x00,
                ],
            ),
            (
                "TVP truncated column ColName",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 0x01, 0x00, INTN, 4,
                ],
            ),
            (
                "TVP OwningSchema exceeding 128 UTF-16 units",
                [
                    &[0, 0, 0xF3, 0, 129][..],
                    &[b'a', 0].repeat(129),
                    &[0, 0xFF, 0xFF, 0x00, 0x00],
                ]
                .concat(),
            ),
            (
                "TVP output parameter (fByRefValue = 0x01)",
                vec![0, 0x01, 0xF3, 0, 0, 0, 0xFF, 0xFF, 0x00, 0x00],
            ),
            (
                "TVP default parameter (fDefaultValue = 0x02, MS-TDS 2.2.6.6)",
                vec![0, 0x02, 0xF3, 0, 0, 0, 0xFF, 0xFF, 0x00, 0x00],
            ),
            (
                "TVP fDefaultValue alongside FRESERVEDBIT bits (0xF6)",
                vec![0, 0xF6, 0xF3, 0, 0, 0, 0xFF, 0xFF, 0x00, 0x00],
            ),
            (
                "TVP_ORDER_UNIQUE ascending with nonzero Reserved1",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 1, 0, INTN, 4, 0, 0x10, 1, 0,
                    1, 0, 0x09, 0, 0,
                ],
            ),
            (
                "TVP BITN column invalid boolean value 0x02 (MS-TDS 2.2.5.4.2)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x00, BITN, 1, 0,    // col 1: BITN(1), ColName=""
                    0x00, // end optional metadata
                    0x01, 1, 0x02, // TVP_ROW: len=1, value=0x02 (invalid BIT)
                    0x00, // end rows
                ],
            ),
            (
                "RPC BIT invalid boolean value 0x02 (MS-TDS 2.2.5.4.1)",
                vec![0, 0, BIT, 0x02],
            ),
            (
                "RPC BITN invalid boolean value 0x02 (MS-TDS 2.2.5.4.2)",
                vec![0, 0, BITN, 1, 1, 0x02],
            ),
            (
                "TVP UDT (0xF0) truncated UDT_INFO_IN_RPC (missing TYPE_NAME)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x01, UDT, 0,
                    0, // UserType, Flags, UDT, DB="", Schema="", EOF
                ],
            ),
            (
                "TVP UDT (0xF0) truncated PLP row cell",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x01, UDT, 0, 0, 1, b'p', 0,    // UDT_INFO_IN_RPC ("p")
                    0,    // ColName = ""
                    0x00, // end optional metadata
                    0x01, 0xFF, 0xFF, // TVP_ROW with truncated PLP length
                ],
            ),
            (
                "TVP UDT (0xF0) non-empty ColName",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x01, UDT, 0, 0, 1, b'p', 0, // UDT_INFO_IN_RPC ("p")
                    1, b'c', 0, // non-empty ColName (forbidden by MS-TDS 2.2.5.5.5.1)
                    0x00, 0x00,
                ],
            ),
            (
                "TVP IMAGE (0x22) max_len exceeding 2GB limit (MS-TDS 2.2.5.4.2)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x00, IMAGE, 0x00, 0x00, 0x00,
                    0x80, // max_len = 0x80000000
                    0, 0x00, 0x00,
                ],
            ),
            (
                "TVP TEXT (0x23) truncated collation (MS-TDS 2.2.5.6)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x00, TEXT, 16, 0, 0, 0, 0x09,
                    0x04, // truncated collation
                ],
            ),
            (
                "TVP NTEXT (0x63) odd byte length in row cell (UTF-16LE)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x00, NTEXT, 16, 0, 0, 0, 0x09, 0x04, 0xD0, 0x00, 0x34,
                    0,    // ColName = ""
                    0x00, // end optional metadata
                    0x01, 3, 0, 0, 0, b'a', 0, b'b', // odd 3-byte NTEXT value
                    0x00,
                ],
            ),
            (
                "TVP IMAGE (0x22) row payload exceeding max_len",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x00, IMAGE, 2, 0, 0, 0,    // max_len = 2
                    0,    // ColName = ""
                    0x00, // end optional metadata
                    0x01, 3, 0, 0, 0, 1, 2, 3, // len = 3 > max_len = 2
                    0x00,
                ],
            ),
            (
                "TVP forbidden legacy INT4 (0x38) column type (MS-TDS 2.2.5.5.5.3)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 0x01, 0x00, 0x38, 0, 0x00, 0x00,
                ],
            ),
            (
                "TVP forbidden legacy BIT (0x32) column type (MS-TDS 2.2.5.5.5.3)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 0x01, 0x00, 0x32, 0, 0x00, 0x00,
                ],
            ),
            (
                "TVP forbidden legacy DATETIME (0x3D) column type (MS-TDS 2.2.5.5.5.3)",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 0x01, 0x00, 0x3D, 0, 0x00, 0x00,
                ],
            ),
            (
                "TVP undefined optional metadata token 0x12",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 0x01, 0x00, INTN, 4, 0, 0x12,
                    1, 0, 1, 0, 0x00, 0x00,
                ],
            ),
            (
                "valid UDT followed by truncated parameter",
                vec![
                    0, 0, 0xF0, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0,
                ],
            ),
        ] {
            let mut body_params = null_int_param("", 0x01);
            body_params.extend_from_slice(&nvarchar_max_param("", Some("")));
            body_params.extend_from_slice(&nvarchar_param("", Some("SELECT 1")));
            body_params.extend_from_slice(&bad_param);
            let err = plans
                .answer(&rpc_body(SP_PREPEXEC, &body_params), &registry)
                .unwrap_err();
            assert!(
                matches!(err, ProtocolError::Protocol(_)),
                "{case}: expected ProtocolError::Protocol, got {err:?}"
            );
        }

        // Spec-valid RPC parameter types not yet implemented by the mock return
        // UnsupportedByMock rather than a client protocol violation.
        for (case, expected_hex, param) in [
            (
                "SSVARIANTTYPE (0x62) NULL",
                "0x62",
                vec![0, 0, 0x62, 0x49, 0x1F, 0, 0, 0, 0, 0, 0],
            ),
            (
                "SSVARIANTTYPE (0x62) valid INT4",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 6, 0, 0, 0, 0x38, 0, 42, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid DECIMALN negative sign 0x00",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 9, 0, 0, 0, 0x6A, 2, 9, 2, 0x00, 1, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid NUMERICN positive sign 0x01",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 9, 0, 0, 0, 0x6C, 2, 9, 2, 0x01, 1, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid DECIMALN precision=28 with 17-byte SqlClient layout",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 21, 0, 0, 0, 0x6A, 2, 28, 2, 0x01, 1, 0, 0, 0, 0,
                    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid DECIMALN precision=10 compact 5-byte value (MS-TDS 2.2.5.5.1.6)",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 9, 0, 0, 0, 0x6A, 2, 10, 2, 0x01, 1, 0, 0, 0,
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid NUMERICN precision=10 full 9-byte value",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 13, 0, 0, 0, 0x6C, 2, 10, 2, 0x00, 1, 0, 0, 0, 0,
                    0, 0, 0,
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid DATETIMEOFFSETN offsets +840 and -840 minutes",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 11, 0, 0, 0, 0x2B, 1, 0, 0, 0, 0, 0, 0, 0, 0x48,
                    0x03, // +840
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 11, 0, 0, 0, 0x2B, 1, 0, 0, 0, 0, 1, 0, 0, 0xB8,
                    0xFC, // -840 on day 1, so the local time stays in range
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid BIGBINARY(4) exact 4-byte payload",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 8, 0, 0, 0, BIGBINARY, 2, 4, 0, 1, 2, 3, 4,
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid BIGCHAR(4) exact 4-byte payload",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 13, 0, 0, 0, BIGCHAR, 7, 0x09, 0x04, 0xD0, 0x00,
                    0x34, 4, 0, b'a', b' ', b' ', b' ',
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid NCHAR(2) exact 4-byte payload",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 13, 0, 0, 0, NCHAR, 7, 0x09, 0x04, 0xD0, 0x00,
                    0x34, 4, 0, b'a', 0, b' ', 0,
                ],
            ),
            (
                "SSVARIANTTYPE (0x62) valid empty BIGVARCHAR (max_bytes=0, data_len=0)",
                "0x62",
                vec![
                    0, 0, 0x62, 0x49, 0x1F, 0, 0, 9, 0, 0, 0, BIGVARCHAR, 7, 0x09, 0x04, 0xD0,
                    0x00, 0x34, 0, 0,
                ],
            ),
            (
                "UDTTYPE (0xF0)",
                "0xf0",
                vec![
                    0, 0, 0xF0, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                ],
            ),
            (
                "TVPTYPE (0xF3) NULL named",
                "0xf3",
                vec![0, 0, 0xF3, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0x00, 0x00],
            ),
            (
                "TVPTYPE (0xF3) FRESERVEDBIT StatusFlags 0xF4 ignored on receipt (MS-TDS 2.2.5.1)",
                "0xf3",
                vec![0, 0xF4, 0xF3, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0x00, 0x00],
            ),
            (
                "TVPTYPE (0xF3) usReserved column bit 11 (0x0800) ignored on input TVP (MS-TDS 2.2.5.5.5.1)",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x08, INTN, 4, 0,    // Flags = 0x0801 (usReserved bit 11)
                    0x00, // end optional metadata
                    0x01, 4, 7, 0, 0, 0,    // TVP_ROW: INTN(4) = 7
                    0x00, // end rows
                ],
            ),
            (
                "TVPTYPE (0xF3) all usReserved bits (0xFC00) and ignored column flags ignored (MS-TDS 2.2.5.5.5.1)",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0xFF, 0xFD, INTN, 4,
                    0,    // Flags = 0xFDFF (all except fDefault 0x0200)
                    0x00, // end optional metadata
                    0x01, 4, 9, 0, 0, 0,    // TVP_ROW: INTN(4) = 9
                    0x00, // end rows
                ],
            ),
            (
                "TVP_ORDER_UNIQUE ascending with clear Reserved1",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 1, 0, INTN, 4, 0, 0x10, 1, 0,
                    1, 0, 0x01, 0, 0,
                ],
            ),
            (
                "TVPTYPE (0xF3) DATETIMEOFFSETN column offset -840 minutes",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x00, 0x2B, 0, 0,    // DATETIMEOFFSETN(0)
                    0x00, // end optional metadata
                    0x01, 8, 0, 0, 0, 1, 0, 0, 0xB8,
                    0xFC, // TVP_ROW, day 1 so local time is in range
                    0x00, // end rows
                ],
            ),
            (
                "TVPTYPE (0xF3) NULL with three empty name parts",
                "0xf3",
                vec![0, 0, 0xF3, 0, 0, 0, 0xFF, 0xFF, 0x00, 0x00],
            ),
            (
                "TVPTYPE (0xF3) single defaulted column (fDefault=0x0200) omits row cell",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x02, INTN, 4,
                    0,    // UserType=0, Flags=NULLABLE|fDefault, INTN(4), ColName=""
                    0x00, // end optional metadata
                    0x01, // TVP_ROW (cell omitted because col 1 has fDefault)
                    0x00, // end rows
                ],
            ),
            (
                "TVPTYPE (0xF3) TVP_COLUMN_ORDERING (0x11) reorders (INTN(4), NVARCHAR) as [2, 1]",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    2, 0, // col_count = 2
                    0, 0, 0, 0, 0x01, 0x00, INTN, 4, 0, // col 1: INTN(4)
                    0, 0, 0, 0, 0x01, 0x00, 0xE7, 10, 0, 0x09, 0x04, 0xD0, 0x00, 0x34,
                    0, // col 2: NVARCHAR(5)
                    0x11, 2, 0, 2, 0, 1, 0,    // TVP_COLUMN_ORDERING: [2, 1]
                    0x00, // end optional metadata
                    0x01, 2, 0, b'a', 0, 4, 42, 0, 0,
                    0,    // TVP_ROW: NVARCHAR("a") then INTN(42)
                    0x00, // end rows
                ],
            ),
            (
                "TVPTYPE (0xF3) BITN column with valid 0x00, 0x01, and NULL rows",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x00, BITN, 1, 0,    // col 1: BITN(1)
                    0x00, // end optional metadata
                    0x01, 1, 0x00, // row 1: false
                    0x01, 1, 0x01, // row 2: true
                    0x01, 0,    // row 3: NULL
                    0x00, // end rows
                ],
            ),
            (
                "TVPTYPE (0xF3) CLR UDT (0xF0) column with fFixedLenCLRType and PLP/NULL rows",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x01,
                    UDT, // UserType=0, Flags=fNullable|fFixedLenCLRType, UDT
                    0, 3, b'd', 0, b'b', 0, b'o', 0, 1, b'p',
                    0,    // UDT_INFO_IN_RPC: "", "dbo", "p"
                    0,    // ColName = ""
                    0x00, // end optional metadata
                    // row 1: PLP 4-byte payload [1,2,3,4] + 0-chunk terminator
                    0x01, 4, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0, 0,
                    // row 2: PLP_NULL
                    0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, // end rows
                ],
            ),
            (
                "TVPTYPE (0xF3) CLR UDT (0xF0) column with empty type name and fDefault",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 0, // TVP header (all empty names)
                    1, 0, // col_count = 1
                    0, 0, 0, 0, 0x01, 0x02, UDT, 0, 0, 0,    // UDT_INFO_IN_RPC empty, fDefault
                    0,    // ColName = ""
                    0x00, // end optional metadata
                    0x01, // TVP_ROW (cell omitted because fDefault is set)
                    0x00, // end rows
                ],
            ),
            (
                "TVPTYPE (0xF3) IMAGE (0x22), TEXT (0x23), and NTEXT (0x63) columns with value and NULL rows",
                "0xf3",
                vec![
                    0, 0, 0xF3, 0, 0, 1, b't', 0, // TVP header
                    3, 0, // col_count = 3
                    // col 1: IMAGE max_len=16
                    0, 0, 0, 0, 0x01, 0x00, IMAGE, 16, 0, 0, 0, 0,
                    // col 2: TEXT max_len=16 + collation
                    0, 0, 0, 0, 0x01, 0x00, TEXT, 16, 0, 0, 0, 0x09, 0x04, 0xD0, 0x00, 0x34, 0,
                    // col 3: NTEXT max_len=16 + collation
                    0, 0, 0, 0, 0x01, 0x00, NTEXT, 16, 0, 0, 0, 0x09, 0x04, 0xD0, 0x00, 0x34, 0,
                    0x00, // end optional metadata
                    // row 1: IMAGE [0xAA, 0xBB], TEXT "hi", NTEXT "a" (UTF-16LE)
                    0x01, 2, 0, 0, 0, 0xAA, 0xBB, 2, 0, 0, 0, b'h', b'i', 2, 0, 0, 0, b'a', 0,
                    // row 2: CHARBIN_NULL (0xFFFFFFFF) for all three
                    0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                    0x00, // end rows
                ],
            ),
            (
                "VECTORTYPE (0xF5) NULL",
                "0xf5",
                vec![0, 0, 0xF5, 20, 0, 0, 0xFF, 0xFF],
            ),
            (
                "VECTORTYPE (0xF5) valid 3-dim float32",
                "0xf5",
                vec![
                    0, 0, 0xF5, 20, 0, 0, 20, 0, 0xA9, 0x01, 3, 0, 0, 0, 0, 0, 0, 0, 0x80, 0x3F, 0,
                    0, 0x00, 0x40, 0, 0, 0x40, 0x40,
                ],
            ),
        ] {
            let mut body_params = null_int_param("", 0x01);
            body_params.extend_from_slice(&nvarchar_max_param("", Some("")));
            body_params.extend_from_slice(&nvarchar_param("", Some("SELECT 1")));
            body_params.extend_from_slice(&param);
            let err = plans
                .answer(&rpc_body(SP_PREPEXEC, &body_params), &registry)
                .unwrap_err();
            assert!(
                matches!(err, ProtocolError::UnsupportedByMock(ref m) if m.contains(expected_hex)),
                "{case}: expected ProtocolError::UnsupportedByMock({expected_hex}), got {err:?}"
            );
        }

        // Named stored procedure with a NULL TVP whose three name parts are all
        // empty (MS-TDS 2.2.5.5.5) must return UnsupportedByMock, not Protocol.
        let named_empty_tvp =
            named_rpc_body("dbo.proc1", &[0, 0, 0xF3, 0, 0, 0, 0xFF, 0xFF, 0x00, 0x00]);
        assert!(
            matches!(
                plans.answer(&named_empty_tvp, &registry),
                Err(ProtocolError::UnsupportedByMock(ref m)) if m.contains("0xf3")
            ),
            "named-procedure NULL TVP with three empty name parts must return UnsupportedByMock"
        );

        // Malformed INTN widths/lengths in @handle reject with Err even when a
        // valid registered @stmt follows.
        for (case, bad_handle) in [
            ("INTN max_len = 0, len = 0", vec![0, 0x01, INTN, 0, 0]),
            ("INTN max_len = 3, len = 0", vec![0, 0x01, INTN, 3, 0]),
            (
                "INTN max_len = 3, len = 3",
                vec![0, 0x01, INTN, 3, 3, 1, 2, 3],
            ),
            (
                "INTN max_len = 5, len = 5",
                vec![0, 0x01, INTN, 5, 5, 1, 2, 3, 4, 5],
            ),
            (
                "INTN max_len = 4, len = 3",
                vec![0, 0x01, INTN, 4, 3, 1, 2, 3],
            ),
            ("INTN max_len = 4, len = 2", vec![0, 0x01, INTN, 4, 2, 1, 2]),
            (
                "INTN max_len = 4, len = 5 (len > max_len)",
                vec![0, 0x01, INTN, 4, 5, 1, 2, 3, 4, 5],
            ),
            (
                "INTN max_len = 8, len = 4",
                vec![0, 0x01, INTN, 8, 4, 1, 2, 3, 4],
            ),
        ] {
            let mut body_params = bad_handle;
            body_params.extend_from_slice(&nvarchar_max_param("", Some("")));
            body_params.extend_from_slice(&nvarchar_max_param("", Some("SELECT 1")));
            let err = plans
                .answer(&rpc_body(SP_PREPEXEC, &body_params), &registry)
                .unwrap_err();
            assert!(
                matches!(err, ProtocolError::Protocol(_)),
                "{case}: expected ProtocolError::Protocol, got {err:?}"
            );
        }

        // Every non-empty truncated prefix of each supported parameter type
        // fails with Err(ProtocolError) rather than panicking or falling back.
        for (case, full_param) in [
            ("INTN", int_param(5)),
            ("INT4", vec![0, 0, INT4, 1, 2, 3, 4]),
            ("NVARCHAR", nvarchar_param("@s", Some("SELECT 1"))),
            ("NCHAR", nchar_param("@s", Some("SELECT 1"))),
            ("NTEXT", ntext_param("@s", Some("SELECT 1"))),
            (
                "NVARCHAR(MAX) PLP",
                nvarchar_max_param("@s", Some("SELECT 1")),
            ),
        ] {
            for cut in 1..full_param.len() {
                let mut body_params = null_int_param("", 0x01);
                body_params.extend_from_slice(&nvarchar_max_param("", Some("")));
                body_params.extend_from_slice(&full_param[..cut]);
                let err = plans
                    .answer(&rpc_body(SP_PREPEXEC, &body_params), &registry)
                    .unwrap_err();
                assert!(
                    matches!(err, ProtocolError::Protocol(_)),
                    "{case} cut at {cut}: expected ProtocolError::Protocol, got {err:?}"
                );
            }
        }

        // None of the lookup misses or malformed calls consumed a handle slot.
        let next = plans
            .answer(&prepexec_body("SELECT 10"), &registry)
            .unwrap();
        assert_eq!(
            next.response,
            build_procedure_results(ten, &[], &[], &[], Some(valid_count + 1))
        );
    }

    /// Named procedures match their exact name case-insensitively first and
    /// fall back to contained UTF-16LE text (for qualified catalog proc tests);
    /// non-statement system procedures (such as `sp_cursorexecute`) also use
    /// the fallback; invalid RPC headers return `Err(ProtocolError)`.
    #[test]
    fn named_procedures_and_non_statement_procs_resolve_deterministically() {
        let mut registry = QueryRegistry::new();
        registry.register("DBO.FAIL", rows("e", 99));
        let mut failing_proc = rows("x", 0);
        failing_proc.terminal_error = Some(TerminalError::new(50000, 16, "proc failed"));
        registry.register("DBO.ERRPROC", failing_proc);
        registry.register("ZZQUALIFIEDZZ", rows("q", 7));
        registry.register("SELECT 2", rows("c", 2));
        let mut plans = PreparedPlans::default();

        // Lower-case named proc matches upper-cased registration directly (raw
        // UTF-16 substring scan would miss lower-case "dbo.fail") and closes
        // with procedure completion tokens (DONEINPROC + RETURNSTATUS + DONEPROC).
        let named_ok = plans
            .answer(&named_rpc_body("dbo.fail", &[]), &registry)
            .unwrap();
        assert_eq!(
            named_ok.response,
            build_procedure_results(registry.get("DBO.FAIL").unwrap(), &[], &[], &[], None)
        );
        let ok_tail = [
            0xFF, 0x01, 0x00, 0xC1, 0x00, 1, 0, 0, 0, 0, 0, 0, 0, // DONEINPROC (MORE, 1 row)
            0x79, 0, 0, 0, 0, // RETURNSTATUS 0
            0xFE, 0x00, 0x00, 0xE0, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, // DONEPROC
        ];
        assert!(
            payload(&named_ok.response).ends_with(&ok_tail),
            "expected DONEINPROC + RETURNSTATUS + DONEPROC, got {:02X?}",
            payload(&named_ok.response)
        );

        // Named procedure ending in a terminal error closes with DONEINPROC
        // (MORE | ERROR) + RETURNSTATUS + DONEPROC (DONE_ERROR) (MS-TDS 2.2.7.8).
        let named_err = plans
            .answer(&named_rpc_body("dbo.errproc", &[]), &registry)
            .unwrap();
        assert_eq!(
            named_err.response,
            build_procedure_results(registry.get("DBO.ERRPROC").unwrap(), &[], &[], &[], None)
        );
        let err_tail = [
            0xFF, 0x03, 0x00, 0xC1, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, // DONEINPROC (MORE | ERROR)
            0x79, 0, 0, 0, 0, // RETURNSTATUS 0
            0xFE, 0x02, 0x00, 0xE0, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, // DONEPROC (DONE_ERROR)
        ];
        assert_eq!(payload(&named_err.response)[0], 0xAA);
        assert!(
            payload(&named_err.response).ends_with(&err_tail),
            "expected DONEINPROC(MORE|ERROR) + RETURNSTATUS + DONEPROC(DONE_ERROR), got {:02X?}",
            payload(&named_err.response)
        );

        // Qualified catalog procedure matches its registered catalog substring.
        assert_eq!(
            plans
                .answer(
                    &named_rpc_body("[ZZQUALIFIEDZZ].sys.sp_tables", &[]),
                    &registry
                )
                .unwrap()
                .response,
            build_procedure_results(registry.get("ZZQUALIFIEDZZ").unwrap(), &[], &[], &[], None)
        );

        // Corrupted RPC header (headers_len < 4, truncated OptionFlags, or
        // unpaired UTF-16 in ProcName) returns Err instead of matching or DONE.
        // With headers_len = 2, bytes [2..6] spell Named("") + OptionFlags(0),
        // so only rejecting headers_len < 4 keeps it from falling back.
        let mut bad_hdr = vec![2, 0, 0, 0, 0, 0];
        bad_hdr.extend_from_slice(&utf16le("SELECT 1"));
        assert!(matches!(
            plans.answer(&bad_hdr, &registry),
            Err(ProtocolError::Protocol(_))
        ));
        let mut truncated_named = named_rpc_body("SELECT 1", &[]);
        truncated_named.pop(); // cuts OptionFlags to 1 byte
        assert!(matches!(
            plans.answer(&truncated_named, &registry),
            Err(ProtocolError::Protocol(_))
        ));
        let mut bad_proc_name = vec![22, 0, 0, 0, 18, 0, 0, 0, 2, 0];
        bad_proc_name.extend_from_slice(&[0; 8]);
        bad_proc_name.extend_from_slice(&[1, 0, 0, 0]);
        bad_proc_name.extend_from_slice(&[1, 0, 0x00, 0xD8, 0, 0]);
        bad_proc_name.extend_from_slice(&utf16le("SELECT 1"));
        assert!(matches!(
            plans.answer(&bad_proc_name, &registry),
            Err(ProtocolError::Protocol(_))
        ));
    }

    /// All 15 MS-TDS 2.2.6.6 special stored procedure names (case-insensitive,
    /// optionally bracketed or `sys.`/`dbo.`-qualified) normalize to their
    /// `ProcID` while keeping their parameter bytes; non-system names stay
    /// unnormalized.
    #[test]
    fn name_encoded_system_procs_normalize_to_proc_ids_and_keep_parameters() {
        let system_procs: [(&str, u16); 15] = [
            ("sp_cursor", 1),
            ("Sp_CursorOpen", 2),
            ("SP_CURSORPREPARE", 3),
            ("sp_cursorexecute", 4),
            ("sys.sp_cursorprepexec", 5),
            ("[sys].[sp_cursorunprepare]", 6),
            ("dbo.sp_cursorfetch", 7),
            ("[DBO].[SP_CURSOROPTION]", 8),
            ("[sp_cursorclose]", 9),
            ("sp_executesql", 10),
            ("sys.sp_prepare", 11),
            ("sp_execute", 12),
            ("Sp_PrepExec", 13),
            ("dbo.sp_prepexecrpc", 14),
            ("[sys].sp_unprepare", 15),
        ];
        for (name, proc_id) in system_procs {
            assert_eq!(
                parse_rpc_proc_call(&named_rpc_body(name, &int_param(7))).unwrap(),
                Some(RpcProcCall {
                    proc_id,
                    first_int: Some(7),
                }),
                "{name}"
            );
        }

        for non_system in [
            "pr",
            "dbo.fail",
            "sys.sp_tables",
            "[ZZQUALIFIEDZZ].sys.sp_tables",
            "app.sp_prepexec",
            "[app].[sp_execute]",
            "sys.dbo.sp_prepexec",
            "[sp_prepexec",
            "sp_prepexec]",
            "master.sys.sp_executesql",
        ] {
            assert_eq!(
                parse_rpc_proc_call(&named_rpc_body(non_system, &int_param(7))).unwrap(),
                None,
                "{non_system}"
            );
        }
    }

    /// Prepared handles are shared across `ProcID`-encoded and name-encoded
    /// `sp_prepexec`, `sp_execute`, and `sp_unprepare` calls (`MS-TDS 2.2.6.6`):
    /// a named `sp_prepexec` allocates a handle, a named `sp_unprepare` frees
    /// an existing handle, and neither encoding falls back to substring scan.
    #[test]
    fn name_encoded_prepared_lifecycle_shares_handles_with_proc_id_calls() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        registry.register("SELECT 10", rows("b", 10));
        let one = registry.get("SELECT 1").unwrap();
        let ten = registry.get("SELECT 10").unwrap();
        let mut plans = PreparedPlans::default();

        // Named sp_prepexec parses @stmt exactly and allocates handle 1.
        let prep_ten = plans
            .answer(
                &named_rpc_body("sp_prepexec", &stmt_params(SP_PREPEXEC, "SELECT 10")),
                &registry,
            )
            .unwrap();
        assert_eq!(
            prep_ten.call,
            Some(RpcProcCall {
                proc_id: SP_PREPEXEC,
                first_int: None,
            })
        );
        assert_eq!(
            prep_ten.response,
            build_procedure_results(ten, &[], &[], &[], Some(1))
        );

        // Named sp_prepexec on an unregistered superstring allocates no handle.
        let unmatched = plans
            .answer(
                &named_rpc_body("SP_PREPEXEC", &stmt_params(SP_PREPEXEC, "SELECT 100")),
                &registry,
            )
            .unwrap();
        assert_eq!(unmatched.response, build_done_response());

        // Handle 1 runs via both ProcID sp_execute and named sys.sp_execute.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_procedure_results(ten, &[], &[], &[], None)
        );
        let named_exec = plans
            .answer(&named_rpc_body("sys.sp_execute", &int_param(1)), &registry)
            .unwrap();
        assert_eq!(
            named_exec.call,
            Some(RpcProcCall {
                proc_id: SP_EXECUTE,
                first_int: Some(1),
            })
        );
        assert_eq!(
            named_exec.response,
            build_procedure_results(ten, &[], &[], &[], None)
        );

        // ProcID sp_prepexec allocates handle 2, then named dbo.sp_unprepare frees it.
        assert_eq!(
            plans
                .answer(&prepexec_body("SELECT 1"), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], Some(2))
        );
        let named_unprep = plans
            .answer(
                &named_rpc_body("dbo.sp_unprepare", &int_param(2)),
                &registry,
            )
            .unwrap();
        assert_eq!(
            named_unprep.call,
            Some(RpcProcCall {
                proc_id: SP_UNPREPARE,
                first_int: Some(2),
            })
        );
        assert_eq!(named_unprep.response, build_procedure_done_response());

        // Handle 2 is now gone for both encodings, even with a string parameter
        // containing "SELECT 1".
        let mut freed_with_param = int_param(2);
        freed_with_param.extend_from_slice(&nvarchar_param("@P1", Some("SELECT 1")));
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &freed_with_param), &registry)
                .unwrap()
                .response,
            build_done_response()
        );
        assert_eq!(
            plans
                .answer(
                    &named_rpc_body("[sp_execute]", &freed_with_param),
                    &registry
                )
                .unwrap()
                .response,
            build_done_response()
        );

        // Handle 1 is still live until ProcID sp_unprepare frees it; a later
        // named sp_unprepare on handle 1 returns lone DONE.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_UNPREPARE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_procedure_done_response()
        );
        assert_eq!(
            plans
                .answer(
                    &named_rpc_body("[sys].[sp_unprepare]", &int_param(1)),
                    &registry
                )
                .unwrap()
                .response,
            build_done_response()
        );
    }

    /// Name-encoded statement-carrying system procedures (`sp_executesql`,
    /// `sp_prepare`, `sp_prepexec`) parse `@stmt` and respond identically to
    /// their `ProcID` equivalents, unimplemented cursor procedures return
    /// `UnsupportedByMock`, and non-system procedures with similar names keep
    /// normal named-procedure dispatch.
    #[test]
    fn name_encoded_statement_system_procs_parse_stmt_exactly() {
        let cases: [(&str, u16); 3] = [
            ("sp_executesql", SP_EXECUTESQL),
            ("[sp_prepare]", SP_PREPARE),
            ("[sys].[sp_prepexec]", SP_PREPEXEC),
        ];
        for (name, proc_id) in cases {
            let default_registry = QueryRegistry::new();
            let mut plans = PreparedPlans::default();
            let unmatched = plans
                .answer(
                    &named_rpc_body(name, &stmt_params(proc_id, "SELECT 10")),
                    &default_registry,
                )
                .unwrap();
            assert_eq!(
                unmatched.response,
                build_done_response(),
                "{name}: unregistered SELECT 10 shadowed by default SELECT 1"
            );

            // The fourth parameter of sp_prepare is @options, not a user value.
            let mut poisoned_params = stmt_params(proc_id, "SELECT @P1");
            poisoned_params.extend_from_slice(&nvarchar_param("@P1", Some("SELECT 1")));
            let poisoned = plans
                .answer(&named_rpc_body(name, &poisoned_params), &default_registry)
                .unwrap();
            if proc_id == SP_PREPARE {
                assert_prepare_option_error(payload(&poisoned.response), "");
            } else {
                assert_eq!(
                    poisoned.response,
                    build_done_response(),
                    "{name}: user parameter poisoned lookup"
                );
            }

            for attempt in 0..10 {
                let mut registry = QueryRegistry::new();
                registry.register("SELECT 1", rows("a", 1));
                registry.register("SELECT 10", rows("b", 10));
                let one = registry.get("SELECT 1").unwrap();
                let ten = registry.get("SELECT 10").unwrap();
                let mut plans = PreparedPlans::default();
                let expected = |r: &QueryResponse, handle| match proc_id {
                    SP_PREPARE => build_procedure_prepare_response(&r.columns, 0, &[0], handle),
                    SP_PREPEXEC => build_procedure_results(r, &[], &[], &[], Some(handle)),
                    _ => build_procedure_results(r, &[], &[], &[], None),
                };
                assert_eq!(
                    plans
                        .answer(
                            &named_rpc_body(name, &stmt_params(proc_id, "SELECT 10")),
                            &registry
                        )
                        .unwrap()
                        .response,
                    expected(ten, 1),
                    "{name} attempt {attempt}: SELECT 10"
                );
                assert_eq!(
                    plans
                        .answer(
                            &named_rpc_body(name, &stmt_params(proc_id, "select 1")),
                            &registry
                        )
                        .unwrap()
                        .response,
                    expected(one, 2),
                    "{name} attempt {attempt}: select 1"
                );
            }
        }

        // Non-system schema proc keeps Named dispatch rather than normalizing to SP_PREPEXEC.
        let mut registry = QueryRegistry::new();
        registry.register("APP.SP_PREPEXEC", rows("u", 42));
        registry.register("SELECT 2", rows("c", 2));
        let mut plans = PreparedPlans::default();
        assert_eq!(
            plans
                .answer(&named_rpc_body("app.sp_prepexec", &[]), &registry)
                .unwrap()
                .response,
            build_procedure_results(
                registry.get("APP.SP_PREPEXEC").unwrap(),
                &[],
                &[],
                &[],
                None
            )
        );

        // Unimplemented cursor system procedures by name return UnsupportedByMock.
        for (name, proc_id) in [
            ("sp_cursoropen", SP_CURSOROPEN),
            ("sys.sp_cursorprepare", SP_CURSORPREPARE),
            ("dbo.sp_cursorprepexec", SP_CURSORPREPEXEC),
        ] {
            assert!(
                matches!(
                    plans.answer(
                        &named_rpc_body(name, &stmt_params(proc_id, "SELECT 2")),
                        &registry
                    ),
                    Err(ProtocolError::UnsupportedByMock(_))
                ),
                "{name} must return UnsupportedByMock"
            );
        }
    }

    /// `MS-TDS 2.2.6.6`: `ProcID` defines only `1..=15` and `ProcName` is
    /// bounded to 1,046 bytes (523 UTF-16 code units). Undefined IDs and
    /// overlong names (BMP and supplementary characters) are rejected with
    /// `Err(ProtocolError)` rather than falling back to substring lookup.
    #[test]
    fn rejects_undefined_proc_ids_and_overlong_proc_names() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        let max_name = "A".repeat(usize::from(MAX_PROC_NAME_UTF16_UNITS));
        registry.register(&max_name, rows("m", 523));
        let over_bmp_name = "B".repeat(usize::from(MAX_PROC_NAME_UTF16_UNITS) + 1);
        registry.register(&over_bmp_name, rows("o", 524));
        // 262 supplementary characters = 262 chars, 524 UTF-16 code units (> 523).
        let over_supplementary_name = "\u{1F600}".repeat(262);
        registry.register(&over_supplementary_name, rows("s", 524));
        let mut plans = PreparedPlans::default();

        // Valid boundary ProcIDs (1 and 15) parse cleanly; SP_CURSOR returns
        // UnsupportedByMock on dispatch, while unknown-handle SP_UNPREPARE returns DONE.
        for valid_id in [SP_CURSOR, SP_UNPREPARE] {
            let body = rpc_body(valid_id, &int_param(7));
            assert_eq!(
                parse_rpc_proc_call(&body).unwrap(),
                Some(RpcProcCall {
                    proc_id: valid_id,
                    first_int: Some(7),
                }),
                "ProcID {valid_id}"
            );
            if valid_id == SP_CURSOR {
                assert!(
                    matches!(
                        plans.answer(&body, &registry),
                        Err(ProtocolError::UnsupportedByMock(_))
                    ),
                    "ProcID {valid_id} must return UnsupportedByMock"
                );
            } else {
                assert_eq!(
                    plans.answer(&body, &registry).unwrap().response,
                    build_done_response(),
                    "ProcID {valid_id}"
                );
            }
        }

        // Undefined ProcIDs (0, 16, 0xFFFF) are rejected even with a parameter
        // containing "SELECT 1".
        for bad_id in [0u16, 16, u16::MAX] {
            let body = rpc_body(bad_id, &nvarchar_param("@p", Some("SELECT 1")));
            assert!(
                matches!(parse_rpc_proc_call(&body), Err(ProtocolError::Protocol(_))),
                "parse_rpc_proc_call accepted undefined ProcID {bad_id}"
            );
            assert!(
                matches!(
                    plans.answer(&body, &registry),
                    Err(ProtocolError::Protocol(_))
                ),
                "answer accepted undefined ProcID {bad_id}"
            );
        }

        // Exact 523-unit ProcName (1,046 bytes) succeeds and matches registry.
        let max_body = named_rpc_body(&max_name, &[]);
        assert_eq!(parse_rpc_proc_call(&max_body).unwrap(), None);
        assert_eq!(
            plans.answer(&max_body, &registry).unwrap().response,
            build_procedure_results(registry.get(&max_name).unwrap(), &[], &[], &[], None)
        );

        // 524-unit BMP and supplementary ProcNames (1,048 bytes) are rejected
        // even when registered and fully supplied.
        for (case, bad_name) in [
            ("524 BMP code units", over_bmp_name.as_str()),
            (
                "262 supplementary chars (524 UTF-16 units)",
                over_supplementary_name.as_str(),
            ),
        ] {
            let body = named_rpc_body(bad_name, &nvarchar_param("@p", Some("SELECT 1")));
            assert!(
                matches!(parse_rpc_proc_call(&body), Err(ProtocolError::Protocol(_))),
                "parse_rpc_proc_call accepted {case}"
            );
            assert!(
                matches!(
                    plans.answer(&body, &registry),
                    Err(ProtocolError::Protocol(_))
                ),
                "answer accepted {case}"
            );
        }
    }

    /// `MS-TDS 2.2.6.6`: the complete parameter stream and trailing
    /// `BatchFlag`/`NoExecFlag` terminator are validated before dispatch or
    /// state mutation across `sp_prepexec`, `sp_execute`, `sp_unprepare`, and
    /// named procedures.
    #[test]
    fn validates_trailing_parameters_and_batch_or_no_exec_flags_before_dispatch() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        registry.register("DBO.PROC1", rows("p", 9));
        let one = registry.get("SELECT 1").unwrap();
        let proc1 = registry.get("DBO.PROC1").unwrap();
        let mut plans = PreparedPlans::default();

        let malformed_tail = [0u8, 0, INTN, 4, 3, 1, 2, 3];

        // 1. Malformed trailing INTN after sp_prepexec's @stmt fails and
        // allocates no handle.
        let mut bad_prep = prepexec_body("SELECT 1");
        bad_prep.extend_from_slice(&malformed_tail);
        assert!(matches!(
            plans.answer(&bad_prep, &registry),
            Err(ProtocolError::Protocol(_))
        ));
        assert!(matches!(
            parse_rpc_proc_call(&bad_prep),
            Err(ProtocolError::Protocol(_))
        ));
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "malformed trailing parameter must not allocate a handle"
        );

        // 2. Trailing NoExecFlag (0xFE) suppresses sp_prepexec without
        // allocating a handle and emits ERROR (0xAA) + DONEPROC (DONE_ERROR).
        let mut no_exec_prep = prepexec_body("SELECT 1");
        no_exec_prep.push(RPC_NO_EXEC_FLAG);
        let suppressed = plans.answer(&no_exec_prep, &registry).unwrap();
        let suppressed_tokens = payload(&suppressed.response);
        assert_eq!(suppressed_tokens[0], 0xAA, "NoExecFlag starts with ERROR");
        assert_eq!(
            &suppressed_tokens[3..7],
            &590u32.to_le_bytes(),
            "NoExecFlag emits SQL Server error 590"
        );
        assert_eq!(suppressed_tokens[7], 1, "NoExecFlag error 590 uses state 1");
        let doneproc_err = [0xFE, 0x02, 0x00, 0xE0, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(
            suppressed_tokens.ends_with(&doneproc_err),
            "NoExecFlag ends with DONEPROC(DONE_ERROR): {:02X?}",
            suppressed_tokens
        );
        assert!(
            !suppressed_tokens.contains(&0xAC),
            "NoExecFlag must not emit RETURNVALUE @handle"
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "NoExecFlag on sp_prepexec must not allocate a handle"
        );

        // 3. Trailing BatchFlag (0xFF) after the final RPC is ignored per
        // MS-TDS 2.2.6.6 and allocates handle 1 normally.
        let mut batch_flag_prep = prepexec_body("SELECT 1");
        batch_flag_prep.push(RPC_BATCH_FLAG);
        let prepared = plans.answer(&batch_flag_prep, &registry).unwrap();
        assert_eq!(
            prepared.response,
            build_procedure_results(one, &[], &[], &[], Some(1))
        );

        // 4. Malformed trailing bytes after sp_execute and sp_unprepare fail,
        // and sp_unprepare leaves handle 1 intact.
        let mut bad_exec = rpc_body(SP_EXECUTE, &int_param(1));
        bad_exec.extend_from_slice(&malformed_tail);
        assert!(matches!(
            plans.answer(&bad_exec, &registry),
            Err(ProtocolError::Protocol(_))
        ));
        let mut bad_unprep = rpc_body(SP_UNPREPARE, &int_param(1));
        bad_unprep.extend_from_slice(&malformed_tail);
        assert!(matches!(
            plans.answer(&bad_unprep, &registry),
            Err(ProtocolError::Protocol(_))
        ));

        // 5. Trailing NoExecFlag on sp_unprepare and sp_execute suppresses
        // execution and leaves handle 1 intact.
        let mut no_exec_unprep = rpc_body(SP_UNPREPARE, &int_param(1));
        no_exec_unprep.push(RPC_NO_EXEC_FLAG);
        let unprep_suppressed = plans.answer(&no_exec_unprep, &registry).unwrap();
        assert_eq!(payload(&unprep_suppressed.response)[0], 0xAA);
        assert!(payload(&unprep_suppressed.response).ends_with(&doneproc_err));

        let mut no_exec_exec = rpc_body(SP_EXECUTE, &int_param(1));
        no_exec_exec.push(RPC_NO_EXEC_FLAG);
        let exec_suppressed = plans.answer(&no_exec_exec, &registry).unwrap();
        assert_eq!(payload(&exec_suppressed.response)[0], 0xAA);
        assert!(payload(&exec_suppressed.response).ends_with(&doneproc_err));

        // Handle 1 is still live and runs with a trailing BatchFlag.
        let mut batch_flag_exec = rpc_body(SP_EXECUTE, &int_param(1));
        batch_flag_exec.push(RPC_BATCH_FLAG);
        assert_eq!(
            plans.answer(&batch_flag_exec, &registry).unwrap().response,
            build_procedure_results(one, &[], &[], &[], None)
        );

        // 6. Named procedure validates its trailing parameters and NoExecFlag/BatchFlag.
        let mut bad_named = named_rpc_body("dbo.proc1", &malformed_tail);
        assert!(matches!(
            plans.answer(&bad_named, &registry),
            Err(ProtocolError::Protocol(_))
        ));
        assert!(matches!(
            parse_rpc_proc_call(&bad_named),
            Err(ProtocolError::Protocol(_))
        ));
        bad_named.clear();

        let mut no_exec_named = named_rpc_body("dbo.proc1", &[RPC_NO_EXEC_FLAG]);
        let named_suppressed = plans.answer(&no_exec_named, &registry).unwrap();
        assert_eq!(payload(&named_suppressed.response)[0], 0xAA);
        assert!(payload(&named_suppressed.response).ends_with(&doneproc_err));
        no_exec_named.clear();

        let batch_flag_named = named_rpc_body("dbo.proc1", &[RPC_BATCH_FLAG]);
        assert_eq!(
            plans.answer(&batch_flag_named, &registry).unwrap().response,
            build_procedure_results(proc1, &[], &[], &[], None)
        );

        // 7. Valid multi-RPC batches (spec-valid RPC(s) after BatchFlag or NoExecFlag)
        // are classified as UnsupportedByMock (not a client protocol violation) without
        // mutating handles, while malformed trailing RPCs remain ProtocolError::Protocol.
        for (flag, label) in [
            (RPC_BATCH_FLAG, "BatchFlag"),
            (RPC_NO_EXEC_FLAG, "NoExecFlag"),
        ] {
            let mut multi = rpc_body(SP_UNPREPARE, &int_param(1));
            multi.push(flag);
            multi.extend_from_slice(&[0xFF, 0xFF, 15, 0, 0, 0]);
            assert!(
                matches!(
                    plans.answer(&multi, &registry),
                    Err(ProtocolError::UnsupportedByMock(msg)) if msg.contains(label)
                ),
                "valid multi-RPC with flag 0x{flag:02X} must return UnsupportedByMock"
            );

            // Chained 3-RPC batch with trailing BatchFlag is also spec-valid.
            multi.push(RPC_BATCH_FLAG);
            multi.extend_from_slice(&[0xFF, 0xFF, 10, 0, 0, 0, RPC_BATCH_FLAG]);
            assert!(
                matches!(
                    plans.answer(&multi, &registry),
                    Err(ProtocolError::UnsupportedByMock(_))
                ),
                "valid 3-RPC batch with flag 0x{flag:02X} must return UnsupportedByMock"
            );

            for (tail_case, bad_tail) in [
                ("truncated NameLenProcID", &[0x01][..]),
                ("undefined ProcID", &[0xFF, 0xFF, 99, 0, 0, 0][..]),
                ("truncated OptionFlags", &[0xFF, 0xFF, 10, 0][..]),
                (
                    "truncated trailing parameter",
                    &[0xFF, 0xFF, 10, 0, 0, 0, 0][..],
                ),
                (
                    "truncated UDT in second RPC (00 00 F0)",
                    &[0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF0][..],
                ),
                (
                    "truncated TVP in second RPC (00 00 F3)",
                    &[0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF3, 0, 0, 1, b't', 0][..],
                ),
                (
                    "valid UDT in second RPC followed by truncated parameter",
                    &[
                        0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF0, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0xFF,
                        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0,
                    ][..],
                ),
            ] {
                let mut malformed = rpc_body(SP_UNPREPARE, &int_param(1));
                malformed.push(flag);
                malformed.extend_from_slice(bad_tail);
                assert!(
                    matches!(
                        plans.answer(&malformed, &registry),
                        Err(ProtocolError::Protocol(_))
                    ),
                    "malformed multi-RPC tail ({tail_case}) with flag 0x{flag:02X} must return Protocol"
                );
            }

            // Valid UDT and TVP parameters inside a trailing RPC remain UnsupportedByMock.
            for (ok_case, ok_tail) in [
                (
                    "valid UDT in second RPC",
                    &[
                        0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF0, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0xFF,
                        0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                    ][..],
                ),
                (
                    "valid NULL TVP in second RPC",
                    &[
                        0xFF, 0xFF, 10, 0, 0, 0, 0, 0, 0xF3, 0, 0, 1, b't', 0, 0xFF, 0xFF, 0x00,
                        0x00,
                    ][..],
                ),
            ] {
                let mut valid_multi = rpc_body(SP_UNPREPARE, &int_param(1));
                valid_multi.push(flag);
                valid_multi.extend_from_slice(ok_tail);
                assert!(
                    matches!(
                        plans.answer(&valid_multi, &registry),
                        Err(ProtocolError::UnsupportedByMock(_))
                    ),
                    "{ok_case} with flag 0x{flag:02X} must return UnsupportedByMock"
                );
            }
        }
        // Handle 1 remained untouched through every rejection and suppression.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], None)
        );
    }

    // MS-TDS 2.2.5.5.1.6: the sign and magnitude are the same in all four
    // containers; sql_variant (2.2.5.5.4) has no inner length prefix.
    fn check_decimal_forms(id: u8, max_len: u8, precision: u8, value: &[u8], valid: bool) {
        let meta = [id, max_len, precision, 2];
        check_value_forms(&meta, &[id, 2, precision, 2], value, valid);
    }

    /// Sends `value` as a direct RPC parameter, a TVP cell and a BulkLoad cell,
    /// each described by the nullable TYPE_INFO `meta` with a one-byte length
    /// prefix, and as a `sql_variant` whose base type and properties are
    /// `variant_head`.
    fn check_value_forms(meta: &[u8], variant_head: &[u8], value: &[u8], valid: bool) {
        let len = u8::try_from(value.len()).unwrap();
        let rpc = |param: &[u8]| {
            let mut body = stmt_rpc_body(10, "SELECT 1");
            body.extend_from_slice(param);
            parse_rpc_proc_call(&body)
        };
        let direct = rpc(&[&[0, 0][..], meta, &[len], value].concat());
        let tvp = rpc(&[
            &[0, 0, 0xF3, 0, 0, 1, b't', 0, 1, 0, 0, 0, 0, 0, 1, 0][..],
            meta,
            &[0, 0, 1, len],
            value,
            &[0],
        ]
        .concat());
        let variant_len = u8::try_from(variant_head.len()).unwrap() + len;
        let variant = rpc(&[
            &[0, 0, 0x62, 0x49, 0x1F, 0, 0][..],
            &[variant_len, 0, 0, 0],
            variant_head,
            value,
        ]
        .concat());
        let bulk = validate_bulk_load_stream(
            &[
                &[0x81, 1, 0, 0, 0, 0, 0, 9, 0][..],
                meta,
                &[0, 0xD1, len],
                value,
                &[0xFD, 0, 0, 0, 0, 0, 0, 0, 0],
            ]
            .concat(),
        );
        let case = format!("{meta:02x?} value {value:02x?}");
        if valid {
            assert_eq!(
                direct.unwrap(),
                Some(RpcProcCall {
                    proc_id: 10,
                    first_int: None
                }),
                "{case}"
            );
            assert_eq!(bulk.unwrap(), 1, "{case}");
        } else {
            assert!(
                matches!(direct, Err(ProtocolError::Protocol(_))),
                "RPC {case}: {direct:?}"
            );
            assert!(
                matches!(bulk, Err(ProtocolError::Protocol(_))),
                "BulkLoad {case}: {bulk:?}"
            );
        }
        for (kind, result) in [("0xf3", tvp), ("0x62", variant)] {
            let err = result.unwrap_err();
            if valid {
                assert!(
                    matches!(&err, ProtocolError::UnsupportedByMock(m) if m.contains(kind)),
                    "{kind} {case}: {err:?}"
                );
            } else {
                assert!(
                    matches!(err, ProtocolError::Protocol(_)),
                    "{kind} {case}: {err:?}"
                );
            }
        }
    }

    #[test]
    fn decimal_padding_is_independent_of_precision() {
        // LocalDB 17.0.4025.3 returned 1.23 for every width (docs/protocols/spec-ambiguities.md).
        for id in [0x6A, 0x6C] {
            for precision in [5, 10, 19, 20, 28, 29, 38] {
                let mut value = [0; 17];
                value[..2].copy_from_slice(&[1, 123]);
                for len in [5, 9, 13, 17] {
                    check_decimal_forms(id, 17, precision, &value[..len], true);
                }
            }
            // Declared maximums below the precision's width, also accepted: each
            // narrower maximum at both edges of every wider precision band.
            for (max_len, precision) in [
                (5, 10),
                (5, 19),
                (5, 20),
                (5, 25),
                (5, 28),
                (5, 29),
                (5, 38),
                (9, 20),
                (9, 28),
                (9, 29),
                (9, 38),
                (13, 29),
                (13, 38),
            ] {
                let mut value = [0; 13];
                value[..2].copy_from_slice(&[1, 123]);
                for len in [5, 9, 13].into_iter().filter(|&len| len <= max_len) {
                    check_decimal_forms(id, max_len, precision, &value[..len.into()], true);
                }
            }
            check_decimal_forms(id, 17, 10, &[2, 123, 0, 0, 0], false);
            check_decimal_forms(id, 17, 10, &[1, 123, 0, 0, 0, 0], false);
            check_decimal_forms(
                id,
                17,
                10,
                &[1, 123, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0],
                false,
            );
            check_decimal_forms(id, 17, 39, &[1, 123, 0, 0, 0], false);
        }
    }

    #[test]
    fn decimal_unscaled_magnitude_must_fit_precision() {
        for id in [0x6A, 0x6C] {
            check_decimal_forms(id, 17, 2, &[1, 99, 0, 0, 0], true);
            check_decimal_forms(id, 17, 2, &[1, 100, 0, 0, 0], false);
        }
        // First rejected magnitudes and widths measured on both signs, scale 2.
        for (precision, limit, widths) in [
            (5, 100_000u128, &[5, 9, 13, 17][..]),
            (10, 10_000_000_000, &[9, 13, 17]),
            (
                38,
                100_000_000_000_000_000_000_000_000_000_000_000_000,
                &[17],
            ),
        ] {
            for id in [0x6A, 0x6C] {
                for sign in [0, 1] {
                    for &len in widths {
                        for (magnitude, valid) in [(limit - 1, true), (limit, false)] {
                            let mut value = [0; 17];
                            value[0] = sign;
                            value[1..].copy_from_slice(&magnitude.to_le_bytes());
                            check_decimal_forms(id, 17, precision, &value[..len], valid);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn date_and_time_values_must_be_in_range() {
        // SQL Server 2025 LocalDB 17.0.4025.3 returned the in-range values and
        // rejected the rest in RPC (8023), TVP (8043), BulkLoad (7339) and
        // sql_variant (8023); docs/protocols/spec-ambiguities.md.
        let le = |n: u64, len: usize| n.to_le_bytes()[..len].to_vec();
        let day = 3_652_058;
        let (t7, t0) = (864_000_000_000, 86_400);
        let dt = |days: i32, ticks: u32| [days.to_le_bytes(), ticks.to_le_bytes()].concat();
        type Case<'a> = (&'a [u8], &'a [u8], Vec<u8>, bool);
        let cases: [Case; 22] = [
            (&[DATEN], &[DATEN, 0], le(day, 3), true),
            (&[DATEN], &[DATEN, 0], le(day + 1, 3), false),
            (&[DATEN], &[DATEN, 0], le(0xFF_FFFF, 3), false),
            (&[TIMEN, 7], &[TIMEN, 1, 7], le(t7 - 1, 5), true),
            (&[TIMEN, 7], &[TIMEN, 1, 7], le(t7, 5), false),
            (&[TIMEN, 0], &[TIMEN, 1, 0], le(t0 - 1, 3), true),
            (&[TIMEN, 0], &[TIMEN, 1, 0], le(t0, 3), false),
            (&[TIMEN, 3], &[TIMEN, 1, 3], le(86_400_000, 4), false),
            (
                &[DATETIME2N, 7],
                &[DATETIME2N, 1, 7],
                [le(t7 - 1, 5), le(day, 3)].concat(),
                true,
            ),
            (
                &[DATETIME2N, 7],
                &[DATETIME2N, 1, 7],
                [le(t7, 5), le(0, 3)].concat(),
                false,
            ),
            (
                &[DATETIME2N, 7],
                &[DATETIME2N, 1, 7],
                [le(0, 5), le(day + 1, 3)].concat(),
                false,
            ),
            (
                &[DATETIMEOFFSETN, 7],
                &[DATETIMEOFFSETN, 1, 7],
                [le(t7 - 1, 5), le(day, 3), le(0, 2)].concat(),
                true,
            ),
            // The local time, UTC plus the offset, leaves the range at both ends.
            (
                &[DATETIMEOFFSETN, 7],
                &[DATETIMEOFFSETN, 1, 7],
                [le(t7 - 1, 5), le(day, 3), le(840, 2)].concat(),
                false,
            ),
            (
                &[DATETIMEOFFSETN, 7],
                &[DATETIMEOFFSETN, 1, 7],
                [le(0, 5), le(0, 3), (-840i16).to_le_bytes().to_vec()].concat(),
                false,
            ),
            (
                &[DATETIMEOFFSETN, 7],
                &[DATETIMEOFFSETN, 1, 7],
                [le(t7, 5), le(0, 3), le(0, 2)].concat(),
                false,
            ),
            (
                &[DATETIMEOFFSETN, 7],
                &[DATETIMEOFFSETN, 1, 7],
                [le(0, 5), le(day + 1, 3), le(0, 2)].concat(),
                false,
            ),
            (
                &[DATETIMN, 8],
                &[DATETIME, 0],
                dt(2_958_463, 25_919_999),
                true,
            ),
            (&[DATETIMN, 8], &[DATETIME, 0], dt(2_958_464, 0), false),
            (&[DATETIMN, 8], &[DATETIME, 0], dt(-53_690, 0), true),
            (&[DATETIMN, 8], &[DATETIME, 0], dt(-53_691, 0), false),
            (&[DATETIMN, 8], &[DATETIME, 0], dt(0, 25_920_000), false),
            (
                &[DATETIMN, 4],
                &[DATETIM4, 0],
                [le(65_535, 2), le(1_439, 2)].concat(),
                true,
            ),
        ];
        for (meta, variant_head, value, valid) in cases {
            check_value_forms(meta, variant_head, &value, valid);
        }
        check_value_forms(&[DATETIMN, 4], &[DATETIM4, 0], &le(1_440 << 16, 4), false);
        // SQL Server refuses fixed DATETIME parameters (8009); the mock checks the
        // value the same way as DATETIMN, which BulkLoad and sql_variant share.
        let mut body = stmt_rpc_body(10, "SELECT 1");
        body.extend_from_slice(&[&[0, 0, DATETIME][..], &dt(0, 25_920_000)].concat());
        assert!(matches!(
            parse_rpc_proc_call(&body),
            Err(ProtocolError::Protocol(m)) if m.contains("2.2.5.5.1.8")
        ));
    }

    /// Trailing user parameters of standard `MS-TDS 2.2.5.4` data types are
    /// validated completely after `@stmt` / `@handle`, and malformed metadata
    /// or lengths on each type are rejected with `Err(ProtocolError)`.
    #[test]
    fn validates_all_supported_trailing_parameter_types() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        let one = registry.get("SELECT 1").unwrap();
        let mut plans = PreparedPlans::default();

        let plp_bytes = |data: &[u8]| {
            let mut out = (data.len() as u64).to_le_bytes().to_vec();
            if !data.is_empty() {
                out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
                out.extend_from_slice(data);
            }
            out.extend_from_slice(&0u32.to_le_bytes());
            out
        };

        let mut bigvarchar_plp = vec![0, 0, BIGVARCHAR, 0xFF, 0xFF];
        bigvarchar_plp.extend_from_slice(&COLLATION);
        bigvarchar_plp.extend_from_slice(&plp_bytes(b"abc"));

        let mut bigvarchar_bounded = vec![0, 0, BIGVARCHAR, 10, 0];
        bigvarchar_bounded.extend_from_slice(&COLLATION);
        bigvarchar_bounded.extend_from_slice(&[3, 0, b'a', b'b', b'c']);

        let mut bigchar = vec![0, 0, BIGCHAR, 4, 0];
        bigchar.extend_from_slice(&COLLATION);
        bigchar.extend_from_slice(&u16::MAX.to_le_bytes());

        let mut bigvarbinary_plp = vec![0, 0, BIGVARBINARY, 0xFF, 0xFF];
        bigvarbinary_plp.extend_from_slice(&plp_bytes(&[1, 2, 3]));

        let bigvarbinary_bounded = vec![0, 0, BIGVARBINARY, 4, 0, 2, 0, 0xDE, 0xAD];
        let bigbinary = vec![0, 0, BIGBINARY, 4, 0, 0xFF, 0xFF];

        let mut text_param = vec![0, 0, TEXT, 4, 0, 0, 0];
        text_param.extend_from_slice(&COLLATION);
        text_param.extend_from_slice(&[2, 0, 0, 0, b'h', b'i']);

        let image_param = vec![0, 0, IMAGE, 4, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF];

        let mut xml_no_schema = vec![0, 0, XML, 0];
        xml_no_schema.extend_from_slice(&plp_bytes(b"<a/>"));

        let mut xml_with_schema = vec![0, 0, XML, 1, 0, 0, 1, 0, b's', 0];
        xml_with_schema.extend_from_slice(&PLP_NULL.to_le_bytes());

        let mut json_param = vec![0, 0, JSON];
        json_param.extend_from_slice(&plp_bytes(b"{}"));

        let valid_trailing_params: [(&str, Vec<u8>); 27] = [
            ("NULLTYPE", vec![0, 0, NULLTYPE]),
            ("INT1", vec![0, 0, INT1, 7]),
            ("BIT", vec![0, 0, BIT, 1]),
            ("INT2", vec![0, 0, INT2, 1, 0]),
            ("DATETIM4", vec![0, 0, DATETIM4, 0, 0, 0, 0]),
            ("FLT4", vec![0, 0, FLT4, 0, 0, 0, 0]),
            ("MONEY4", vec![0, 0, MONEY4, 0, 0, 0, 0]),
            ("MONEY", vec![0, 0, MONEY, 0, 0, 0, 0, 0, 0, 0, 0]),
            ("DATETIME", vec![0, 0, DATETIME, 0, 0, 0, 0, 0, 0, 0, 0]),
            ("FLT8", vec![0, 0, FLT8, 0, 0, 0, 0, 0, 0, 0, 0]),
            ("INT8", vec![0, 0, INT8, 1, 0, 0, 0, 0, 0, 0, 0]),
            ("BITN", vec![0, 0, BITN, 1, 1, 1]),
            ("FLTN", vec![0, 0, FLTN, 4, 4, 0, 0, 0, 0]),
            ("MONEYN", vec![0, 0, MONEYN, 8, 0]),
            (
                "DATETIMN",
                vec![0, 0, DATETIMN, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0],
            ),
            ("GUID", vec![0, 0, GUID, 16, 0]),
            ("DATEN", vec![0, 0, DATEN, 3, 1, 2, 3]),
            ("TIMEN scale 2", vec![0, 0, TIMEN, 2, 3, 1, 2, 3]),
            (
                "DATETIME2N scale 4",
                vec![0, 0, DATETIME2N, 4, 7, 1, 2, 3, 4, 5, 6, 7],
            ),
            (
                "DATETIMEOFFSETN scale 7",
                vec![
                    0,
                    0,
                    DATETIMEOFFSETN,
                    7,
                    10,
                    1,
                    2,
                    3,
                    4,
                    5,
                    6,
                    7,
                    8,
                    0x48,
                    0x03,
                ],
            ),
            (
                "DECIMALN",
                vec![0, 0, DECIMALN, 9, 18, 2, 5, 1, 42, 0, 0, 0],
            ),
            ("NUMERICN NULL", vec![0, 0, NUMERICN, 17, 38, 0, 0]),
            ("BIGVARCHAR PLP", bigvarchar_plp),
            ("BIGVARCHAR bounded", bigvarchar_bounded),
            ("BIGCHAR NULL", bigchar),
            ("BIGVARBINARY PLP", bigvarbinary_plp),
            ("BIGVARBINARY bounded", bigvarbinary_bounded),
        ];
        let mut all_valid = prepexec_body("SELECT 1");
        for (_, param) in &valid_trailing_params {
            all_valid.extend_from_slice(param);
        }
        all_valid.extend_from_slice(&bigbinary);
        all_valid.extend_from_slice(&text_param);
        all_valid.extend_from_slice(&image_param);
        all_valid.extend_from_slice(&xml_no_schema);
        all_valid.extend_from_slice(&xml_with_schema);
        all_valid.extend_from_slice(&json_param);

        assert_eq!(
            plans.answer(&all_valid, &registry).unwrap().response,
            build_procedure_results(one, &[], &[], &[], Some(1))
        );

        let invalid_trailing_params: [(&str, Vec<u8>); 12] = [
            ("BITN max_len = 2", vec![0, 0, BITN, 2, 1, 1]),
            ("FLTN max_len = 2", vec![0, 0, FLTN, 2, 2, 0, 0]),
            ("GUID max_len = 8", vec![0, 0, GUID, 8, 0]),
            ("DATEN len = 4", vec![0, 0, DATEN, 4, 1, 2, 3, 4]),
            ("TIMEN scale = 8", vec![0, 0, TIMEN, 8, 0]),
            (
                "TIMEN scale 2 wrong len",
                vec![0, 0, TIMEN, 2, 4, 1, 2, 3, 4],
            ),
            ("DECIMALN bad precision", vec![0, 0, DECIMALN, 5, 0, 0, 0]),
            (
                "DECIMALN bad len",
                vec![0, 0, DECIMALN, 9, 10, 2, 6, 1, 2, 3, 4, 5, 6],
            ),
            (
                "BIGVARBINARY max_len = 8001",
                vec![0, 0, BIGVARBINARY, 0x41, 0x1F, 0, 0],
            ),
            (
                "BIGBINARY max_len = 0xFFFF",
                vec![0, 0, BIGBINARY, 0xFF, 0xFF, 0, 0],
            ),
            ("XML bad schema_present", vec![0, 0, XML, 2, 0]),
            (
                "IMAGE max_len > 2GB",
                vec![0, 0, IMAGE, 0, 0, 0, 0x80, 0xFF, 0xFF, 0xFF, 0xFF],
            ),
        ];
        for (case, bad_param) in invalid_trailing_params {
            let mut body = prepexec_body("SELECT 1");
            body.extend_from_slice(&bad_param);
            assert!(
                matches!(
                    plans.answer(&body, &registry),
                    Err(ProtocolError::Protocol(_))
                ),
                "{case}"
            );
        }
    }

    /// `MS-TDS 2.2.6.6`: `StatusFlags.fDefaultValue` (`0x02`) discards the
    /// encoded payload after wire validation so default-valued `@handle` or
    /// `@stmt` parameters neither execute/unprepare a live handle nor match a
    /// registered statement, while malformed wire bytes still return `Err`.
    #[test]
    fn default_value_flag_discards_handle_and_statement_payloads() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        registry.register("SELECT 2", rows("b", 2));
        let one = registry.get("SELECT 1").unwrap();
        let two = registry.get("SELECT 2").unwrap();
        let mut plans = PreparedPlans::default();

        // Prepare live handle 1 for SELECT 1.
        assert_eq!(
            plans
                .answer(&prepexec_body("SELECT 1"), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], Some(1))
        );

        let default_handle_1 = [0u8, DEFAULT_VALUE_FLAG, INTN, 4, 4, 1, 0, 0, 0];
        assert_eq!(
            parse_rpc_proc_call(&rpc_body(SP_UNPREPARE, &default_handle_1)).unwrap(),
            Some(RpcProcCall {
                proc_id: SP_UNPREPARE,
                first_int: None,
            })
        );

        // Default-valued @handle on sp_unprepare must NOT free handle 1.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_UNPREPARE, &default_handle_1), &registry)
                .unwrap()
                .response,
            build_done_response()
        );
        // Default-valued @handle on sp_execute must NOT run handle 1.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &default_handle_1), &registry)
                .unwrap()
                .response,
            build_done_response()
        );
        // Handle 1 is still live.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], None)
        );

        // Default-valued @stmt on sp_prepexec and sp_executesql must NOT match
        // SELECT 1 or allocate a handle.
        let mut default_stmt = nvarchar_max_param("", Some("SELECT 1"));
        default_stmt[1] = DEFAULT_VALUE_FLAG;
        let mut prep_default_stmt = null_int_param("", 0x01);
        prep_default_stmt.extend_from_slice(&nvarchar_max_param("", Some("")));
        prep_default_stmt.extend_from_slice(&default_stmt);
        assert_eq!(
            plans
                .answer(&rpc_body(SP_PREPEXEC, &prep_default_stmt), &registry)
                .unwrap()
                .response,
            build_done_response()
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTESQL, &default_stmt), &registry)
                .unwrap()
                .response,
            build_done_response()
        );

        // Default-valued OUTPUT @handle carrying live handle 1 on sp_prepexec
        // prepares SELECT 2 under handle 2 without releasing handle 1.
        let mut prep_default_handle = vec![
            0,
            DEFAULT_VALUE_FLAG | BY_REF_VALUE_FLAG,
            INTN,
            4,
            4,
            1,
            0,
            0,
            0,
        ];
        prep_default_handle.extend_from_slice(&nvarchar_max_param("", Some("")));
        prep_default_handle.extend_from_slice(&nvarchar_max_param("", Some("SELECT 2")));
        assert_eq!(
            plans
                .answer(&rpc_body(SP_PREPEXEC, &prep_default_handle), &registry)
                .unwrap()
                .response,
            build_procedure_results(two, &[], &[], &[], Some(2))
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], None),
            "default-valued @handle on sp_prepexec must not release handle 1"
        );

        // Malformed wire bytes with fDefaultValue still return Err.
        let bad_default = [0u8, DEFAULT_VALUE_FLAG, INTN, 4, 3, 1, 2, 3];
        assert!(matches!(
            plans.answer(&rpc_body(SP_UNPREPARE, &bad_default), &registry),
            Err(ProtocolError::Protocol(_))
        ));
    }

    /// Unused Unicode parameters (`@params` and trailing user parameters in
    /// bounded `NVARCHAR`, `NCHAR`, `NVARCHAR(MAX)` PLP, and `NTEXT`) validate
    /// lengths and 2-byte UTF-16 alignment without decoding to a Rust `String`,
    /// accepting unpaired UTF-16 surrogates preserved by SQL Server while still
    /// rejecting odd byte lengths and rejecting unpaired surrogates in `@stmt`.
    #[test]
    fn unused_unicode_parameters_allow_unpaired_surrogates_but_reject_odd_byte_lengths() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        let one = registry.get("SELECT 1").unwrap();
        let mut plans = PreparedPlans::default();

        let raw_ushort = |type_id: u8, bytes: &[u8]| {
            let mut p = param_prefix("@u", 0);
            p.push(type_id);
            p.extend_from_slice(&8000u16.to_le_bytes());
            p.extend_from_slice(&COLLATION);
            p.extend_from_slice(&u16::try_from(bytes.len()).unwrap().to_le_bytes());
            p.extend_from_slice(bytes);
            p
        };
        let raw_plp = |bytes: &[u8]| {
            let mut p = param_prefix("@p", 0);
            p.extend_from_slice(&[NVARCHAR, 0xFF, 0xFF]);
            p.extend_from_slice(&COLLATION);
            p.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            p.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
            p.extend_from_slice(bytes);
            p.extend_from_slice(&0u32.to_le_bytes());
            p
        };
        let raw_ntext = |bytes: &[u8]| {
            let mut p = param_prefix("@t", 0);
            p.push(NTEXT);
            let len = u32::try_from(bytes.len()).unwrap();
            p.extend_from_slice(&len.to_le_bytes());
            p.extend_from_slice(&COLLATION);
            p.extend_from_slice(&len.to_le_bytes());
            p.extend_from_slice(bytes);
            p
        };

        // Unpaired UTF-16 surrogate 0xD800 + 'A' (4 bytes, valid 2-byte alignment).
        let unpaired = [0x00u8, 0xD8, b'A', 0x00];
        let mut body = prepexec_body("SELECT 1");
        body.extend_from_slice(&raw_ushort(NVARCHAR, &unpaired));
        body.extend_from_slice(&raw_ushort(NCHAR, &unpaired));
        body.extend_from_slice(&raw_plp(&unpaired));
        body.extend_from_slice(&raw_ntext(&unpaired));
        assert_eq!(
            plans.answer(&body, &registry).unwrap().response,
            build_procedure_results(one, &[], &[], &[], Some(1))
        );

        // Also allowed in @params (non-lookup slot) and on sp_execute.
        let mut prep_with_unpaired_params_decl = null_int_param("", 0x01);
        prep_with_unpaired_params_decl.extend_from_slice(&raw_ushort(NVARCHAR, &unpaired));
        prep_with_unpaired_params_decl.extend_from_slice(&nvarchar_max_param("", Some("SELECT 1")));
        assert_eq!(
            plans
                .answer(
                    &rpc_body(SP_PREPEXEC, &prep_with_unpaired_params_decl),
                    &registry
                )
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], Some(2))
        );

        // Odd byte lengths remain rejected across every unused Unicode form.
        let odd = [b'A', 0x00, b'B'];
        for (case, bad) in [
            ("bounded NVARCHAR odd bytes", raw_ushort(NVARCHAR, &odd)),
            ("bounded NCHAR odd bytes", raw_ushort(NCHAR, &odd)),
            ("NVARCHAR(MAX) PLP odd bytes", raw_plp(&odd)),
            ("NTEXT odd bytes", raw_ntext(&odd)),
        ] {
            let mut bad_body = prepexec_body("SELECT 1");
            bad_body.extend_from_slice(&bad);
            assert!(
                matches!(
                    plans.answer(&bad_body, &registry),
                    Err(ProtocolError::Protocol(_))
                ),
                "{case}"
            );
        }
    }

    /// `sp_prepexec` treats `@handle` as in/out: passing a prior live handle
    /// releases that old plan (after validation and `NoExecFlag` checks) before
    /// preparing its replacement, so the old handle can no longer execute while
    /// the new handle runs the new query.
    #[test]
    fn prepexec_releases_piggybacked_input_handle() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        registry.register("SELECT 2", rows("b", 2));
        let mut failing = rows("x", 0);
        failing.terminal_error = Some(TerminalError::new(208, 16, "Invalid object name 'x'."));
        registry.register("SELECT * FROM X", failing);
        let one = registry.get("SELECT 1").unwrap();
        let two = registry.get("SELECT 2").unwrap();
        let fail_reg = registry.get("SELECT * FROM X").unwrap();
        let mut plans = PreparedPlans::default();

        // Prepare SELECT 1 -> handle 1.
        assert_eq!(
            plans
                .answer(&prepexec_body("SELECT 1"), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], Some(1))
        );

        // Re-prepare SELECT 2 with piggybacked input handle 1 -> releases
        // handle 1 and allocates handle 2.
        let mut piggyback = int_param(1);
        piggyback[1] = 0x01; // fByRefValue
        piggyback.extend_from_slice(&nvarchar_max_param("", Some("")));
        piggyback.extend_from_slice(&nvarchar_max_param("", Some("SELECT 2")));
        assert_eq!(
            plans
                .answer(&rpc_body(SP_PREPEXEC, &piggyback), &registry)
                .unwrap()
                .response,
            build_procedure_results(two, &[], &[], &[], Some(2))
        );
        // Old handle 1 no longer executes; new handle 2 runs SELECT 2.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "old handle 1 must be released by piggybacked sp_prepexec"
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(2)), &registry)
                .unwrap()
                .response,
            build_procedure_results(two, &[], &[], &[], None)
        );

        // Piggybacked input handle 2 (via fixed INT4) on a failing prepare
        // still releases handle 2 while issuing no new handle.
        let mut piggyback_fail = vec![0, 0x01, INT4, 2, 0, 0, 0];
        piggyback_fail.extend_from_slice(&nvarchar_max_param("", Some("")));
        piggyback_fail.extend_from_slice(&nvarchar_max_param("", Some("SELECT * FROM X")));
        assert_eq!(
            plans
                .answer(&rpc_body(SP_PREPEXEC, &piggyback_fail), &registry)
                .unwrap()
                .response,
            build_procedure_results(fail_reg, &[], &[], &[], None)
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(2)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "old handle 2 must be released even when replacement prepare fails"
        );

        // Prepare handle 3, then verify malformed tail and NoExecFlag do NOT
        // release handle 3.
        assert_eq!(
            plans
                .answer(&prepexec_body("SELECT 1"), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], Some(3))
        );
        let mut piggyback_no_exec = int_param(3);
        piggyback_no_exec[1] = 0x01;
        piggyback_no_exec.extend_from_slice(&nvarchar_max_param("", Some("")));
        piggyback_no_exec.extend_from_slice(&nvarchar_max_param("", Some("SELECT 2")));
        let mut piggyback_bad = rpc_body(SP_PREPEXEC, &piggyback_no_exec);
        piggyback_bad.extend_from_slice(&[0, 0, INTN, 4, 3, 1, 2, 3]);
        assert!(matches!(
            plans.answer(&piggyback_bad, &registry),
            Err(ProtocolError::Protocol(_))
        ));
        let mut piggyback_suppressed = rpc_body(SP_PREPEXEC, &piggyback_no_exec);
        piggyback_suppressed.push(RPC_NO_EXEC_FLAG);
        let suppressed = plans.answer(&piggyback_suppressed, &registry).unwrap();
        assert_eq!(payload(&suppressed.response)[0], 0xAA);

        // Handle 3 survived both malformed and NoExecFlag piggybacks.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(3)), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], None)
        );

        // Incomplete sp_prepexec calls (< 3 arguments, whether by-value or OUTPUT,
        // by ProcID 13 or by name) return lookup-miss DONE and must NOT release
        // live handle 3.
        for (case, status, with_params_arg) in [
            ("1 arg by value", 0x00u8, false),
            ("1 arg OUTPUT", BY_REF_VALUE_FLAG, false),
            ("2 args by value", 0x00u8, true),
            ("2 args OUTPUT", BY_REF_VALUE_FLAG, true),
        ] {
            let mut incomplete = int_param(3);
            incomplete[1] = status;
            if with_params_arg {
                incomplete.extend_from_slice(&nvarchar_max_param("", Some("")));
            }
            for (encoding, body) in [
                ("ProcID 13", rpc_body(SP_PREPEXEC, &incomplete)),
                (
                    "named sp_prepexec",
                    named_rpc_body("sp_prepexec", &incomplete),
                ),
            ] {
                assert_eq!(
                    plans.answer(&body, &registry).unwrap().response,
                    build_done_response(),
                    "{case} ({encoding}) must return lookup-miss DONE"
                );
                assert_eq!(
                    plans
                        .answer(&rpc_body(SP_EXECUTE, &int_param(3)), &registry)
                        .unwrap()
                        .response,
                    build_procedure_results(one, &[], &[], &[], None),
                    "handle 3 must remain executable after incomplete sp_prepexec: {case} ({encoding})"
                );
            }
        }

        // Control: a complete 3-arg OUTPUT sp_prepexec still releases handle 3
        // and replaces it with handle 4.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_PREPEXEC, &piggyback_no_exec), &registry)
                .unwrap()
                .response,
            build_procedure_results(two, &[], &[], &[], Some(4))
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(3)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "complete 3-arg OUTPUT sp_prepexec must still release old handle 3"
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(4)), &registry)
                .unwrap()
                .response,
            build_procedure_results(two, &[], &[], &[], None)
        );

        // sp_unprepare with an extra argument keeps live handle 4 intact (SQL
        // Server returns 8144 and leaves the handle live); 1-arg sp_unprepare
        // frees it.
        let extra_unprepare = [int_param(4), int_param(1)].concat();
        assert_eq!(
            plans
                .answer(&rpc_body(SP_UNPREPARE, &extra_unprepare), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "sp_unprepare with 2 arguments must not free handle 4"
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(4)), &registry)
                .unwrap()
                .response,
            build_procedure_results(two, &[], &[], &[], None),
            "handle 4 must remain executable after 2-arg sp_unprepare"
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_UNPREPARE, &int_param(4)), &registry)
                .unwrap()
                .response,
            build_procedure_done_response()
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(4)), &registry)
                .unwrap()
                .response,
            build_done_response(),
            "1-arg sp_unprepare must free handle 4"
        );
    }

    /// `MS-TDS 2.2.5.3`: `ALL_HEADERS` enclosed headers (types, lengths,
    /// bounds, duplicates, and required Transaction Descriptor) are validated
    /// before RPC dispatch so malformed headers return `Err` without mutating
    /// prepared-handle state.
    #[test]
    fn rejects_malformed_all_headers_without_mutating_handles() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        let one = registry.get("SELECT 1").unwrap();
        let mut plans = PreparedPlans::default();

        // Prepare live handle 1 so we can also prove malformed ALL_HEADERS
        // never releases or allocates handles.
        assert_eq!(
            plans
                .answer(&prepexec_body("SELECT 1"), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], Some(1))
        );

        let rpc_tail = &prepexec_body("SELECT 1")[22..];

        // HeaderLength = 0 inside TotalLength = 22.
        let mut zero_header_len = vec![22, 0, 0, 0, 0, 0, 0, 0, 2, 0];
        zero_header_len.extend_from_slice(&[0; 12]);
        zero_header_len.extend_from_slice(rpc_tail);

        // Wrong TransactionDescriptor HeaderLength (20 instead of 18).
        let mut wrong_td_len = vec![24, 0, 0, 0, 20, 0, 0, 0, 2, 0];
        wrong_td_len.extend_from_slice(&[0; 14]);
        wrong_td_len.extend_from_slice(rpc_tail);

        // Undefined HeaderType (0x0099) inside ALL_HEADERS.
        let mut unknown_header_type = vec![22, 0, 0, 0, 18, 0, 0, 0, 0x99, 0];
        unknown_header_type.extend_from_slice(&[0; 12]);
        unknown_header_type.extend_from_slice(rpc_tail);

        // Missing TransactionDescriptor (TotalLength = 4).
        let mut empty_all_headers = vec![4, 0, 0, 0];
        empty_all_headers.extend_from_slice(rpc_tail);

        // Duplicate TransactionDescriptor headers (2 x 18 + 4 = 40).
        let mut duplicate_td = vec![40, 0, 0, 0];
        for _ in 0..2 {
            duplicate_td.extend_from_slice(&[18, 0, 0, 0, 2, 0]);
            duplicate_td.extend_from_slice(&[0; 8]);
            duplicate_td.extend_from_slice(&[1, 0, 0, 0]);
        }
        duplicate_td.extend_from_slice(rpc_tail);

        // Piggybacked sp_prepexec with HeaderLength = 0 carrying handle 1.
        let mut piggyback_bad_hdr = vec![22, 0, 0, 0, 0, 0, 0, 0, 2, 0];
        piggyback_bad_hdr.extend_from_slice(&[0; 12]);
        let mut piggyback_params = int_param(1);
        piggyback_params[1] = 0x01;
        piggyback_params.extend_from_slice(&nvarchar_max_param("", Some("")));
        piggyback_params.extend_from_slice(&nvarchar_max_param("", Some("SELECT 1")));
        piggyback_bad_hdr.extend_from_slice(&[0xFF, 0xFF, 13, 0, 0, 0]);
        piggyback_bad_hdr.extend_from_slice(&piggyback_params);

        for (case, bad) in [
            ("HeaderLength = 0 inside TotalLength = 22", zero_header_len),
            ("TransactionDescriptor HeaderLength = 20", wrong_td_len),
            ("undefined HeaderType 0x0099", unknown_header_type),
            ("missing TransactionDescriptor", empty_all_headers),
            ("duplicate TransactionDescriptor", duplicate_td),
            (
                "piggybacked sp_prepexec with HeaderLength = 0",
                piggyback_bad_hdr,
            ),
        ] {
            assert!(
                matches!(parse_rpc_proc_call(&bad), Err(ProtocolError::Protocol(_))),
                "parse_rpc_proc_call: {case}"
            );
            assert!(
                matches!(
                    plans.answer(&bad, &registry),
                    Err(ProtocolError::Protocol(_))
                ),
                "answer: {case}"
            );
        }

        // Handle 1 survived untouched and no handle 2 was allocated.
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(1)), &registry)
                .unwrap()
                .response,
            build_procedure_results(one, &[], &[], &[], None)
        );
        assert_eq!(
            plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(2)), &registry)
                .unwrap()
                .response,
            build_done_response()
        );
    }

    /// Fallback UTF-16 matching on unregistered named procedures excludes
    /// `fDefaultValue` parameter payloads while preserving qualified procedure
    /// names and non-default parameter matches.
    #[test]
    fn fallback_matching_excludes_default_valued_parameters() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        registry.register("SELECT 2", rows("b", 2));
        registry.register("ZZQUALIFIEDZZ", rows("q", 7));
        let two = registry.get("SELECT 2").unwrap();
        let qual = registry.get("ZZQUALIFIEDZZ").unwrap();
        let mut plans = PreparedPlans::default();

        let mut default_select_1 = nvarchar_param("@p", Some("SELECT 1"));
        default_select_1[1 + 2 * 2] = DEFAULT_VALUE_FLAG; // status after "@p" (2 UTF-16 units)

        // Unregistered named proc with ONLY a default-valued parameter carrying
        // "SELECT 1" must return lone DONE, not SELECT 1's rows.
        assert_eq!(
            plans
                .answer(
                    &named_rpc_body("dbo.unregistered", &default_select_1),
                    &registry
                )
                .unwrap()
                .response,
            build_done_response(),
            "named fallback must ignore default-valued parameter payload"
        );

        // Qualified catalog procedure name still matches even alongside a
        // default-valued parameter carrying a longer/other registered query.
        assert_eq!(
            plans
                .answer(
                    &named_rpc_body("[ZZQUALIFIEDZZ].sys.sp_tables", &default_select_1),
                    &registry
                )
                .unwrap()
                .response,
            build_procedure_results(qual, &[], &[], &[], None)
        );

        // Non-default parameter still matches on named procedures when paired
        // with a default-valued parameter.
        let mut mixed_params = default_select_1.clone();
        mixed_params.extend_from_slice(&nvarchar_param("@q", Some("SELECT 2")));
        assert_eq!(
            plans
                .answer(
                    &named_rpc_body("dbo.unregistered", &mixed_params),
                    &registry
                )
                .unwrap()
                .response,
            build_procedure_results(two, &[], &[], &[], None)
        );
    }

    /// LocalDB 17.0.4025.3 (MS-TDS 2.2.6.6 in docs/protocols/spec-ambiguities.md):
    /// `sp_prepexec` echoes an OUTPUT `@handle`'s name with flags 0, and refuses a
    /// by-value one with error 591 before releasing, preparing or running anything.
    #[test]
    fn prepexec_echoes_output_handle_and_refuses_by_value() {
        let mut registry = QueryRegistry::new();
        registry.register("SELECT 1", rows("a", 1));
        let params = |name: &str, status: u8, handle: Option<i32>| {
            let mut p = param_prefix(name, status);
            match handle {
                None => p.extend_from_slice(&[INTN, 4, 0]),
                Some(h) => {
                    p.extend_from_slice(&[INTN, 4, 4]);
                    p.extend_from_slice(&h.to_le_bytes());
                }
            }
            p.extend_from_slice(&nvarchar_max_param("", Some("")));
            p.extend_from_slice(&nvarchar_max_param("", Some("SELECT 1")));
            p
        };
        // RETURNSTATUS 0, RETURNVALUE (ordinal 0, status 1, flags 0, INTN 4) and DONEPROC.
        let echoed = |name: &str, handle: i32| {
            let mut tail = vec![0x79, 0, 0, 0, 0, 0xAC, 0, 0];
            tail.push(name.encode_utf16().count().try_into().unwrap());
            tail.extend(utf16le(name));
            tail.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, INTN, 4, 4]);
            tail.extend_from_slice(&handle.to_le_bytes());
            tail.extend_from_slice(&[0xFE, 0, 0, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            tail
        };
        let message = utf16le(
            "sp_prepexec: The formal parameter \"@handle\" was defined as OUTPUT, \
             but the actual parameter was not declared as OUTPUT.",
        );
        // The mock leaves ServerName and ProcName empty; for a call by name SQL Server
        // sends ProcName `sp_prepexec` (docs/protocols/spec-ambiguities.md).
        let mut refused = vec![0xAA];
        refused.extend_from_slice(&u16::try_from(14 + message.len()).unwrap().to_le_bytes());
        refused.extend_from_slice(&[0x4F, 2, 0, 0, 53, 16]);
        refused.extend_from_slice(&u16::try_from(message.len() / 2).unwrap().to_le_bytes());
        refused.extend_from_slice(&message);
        refused.extend_from_slice(&[0, 0, 1, 0, 0, 0]);
        refused.extend_from_slice(&[0xFE, 2, 0, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

        for encode in [
            (|p: &[u8]| rpc_body(SP_PREPEXEC, p)) as fn(&[u8]) -> Vec<u8>,
            |p: &[u8]| named_rpc_body("sp_prepexec", p),
        ] {
            let mut plans = PreparedPlans::default();
            for (handle, name) in [(1, ""), (2, "@handle"), (3, "@h")] {
                let answer = plans
                    .answer(&encode(&params(name, BY_REF_VALUE_FLAG, None)), &registry)
                    .unwrap();
                let tokens = payload(&answer.response);
                assert_eq!(tokens[0], 0x81, "{name:?} runs the statement");
                assert!(tokens.ends_with(&echoed(name, handle)), "{tokens:02X?}");
            }
            for (name, handle) in [("", None), ("@handle", None), ("", Some(3))] {
                let answer = plans
                    .answer(&encode(&params(name, 0, handle)), &registry)
                    .unwrap();
                assert_eq!(payload(&answer.response), refused, "{name:?} {handle:?}");
            }
            let execute = plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(3)), &registry)
                .unwrap();
            assert_eq!(payload(&execute.response)[0], 0x81, "handle 3 stays live");

            // An OUTPUT handle is in/out: a live one is released and replaced.
            let replaced = plans
                .answer(&encode(&params("", BY_REF_VALUE_FLAG, Some(3))), &registry)
                .unwrap();
            assert!(payload(&replaced.response).ends_with(&echoed("", 4)));
            let released = plans
                .answer(&rpc_body(SP_EXECUTE, &int_param(3)), &registry)
                .unwrap();
            assert_eq!(
                payload(&released.response),
                &[0xFD, 0, 0, 0xC1, 0, 0, 0, 0, 0, 0, 0, 0, 0]
            );
        }
    }
}
