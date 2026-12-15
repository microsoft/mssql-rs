// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Internal parse/convert entry points re-exposed as safe wrappers for
//! coverage-guided fuzzing (`fuzz/`). Compiled only under `--cfg fuzzing`, which
//! cargo-fuzz sets, so the shipped driver's FFI surface is unchanged.
//!
//! Each wrapper drives one deterministic, side-effect-free decoder over
//! caller-controlled bytes — the same inputs an application feeds across the
//! ODBC boundary — and discards the decoded value. The fuzzer is hunting for
//! panics, hangs, and (for the pointer readers) out-of-bounds reads, not for a
//! particular result.

use crate::api::escape::{
    describe_text, executable_marker_count, translate_and_rewrite, translate_escapes,
    translate_for_execution, translate_for_execution_reference,
};
use crate::api::odbc_types::{
    SQL_ATTR_ODBC_VERSION, SQL_C_BINARY, SQL_C_BIT, SQL_C_CHAR, SQL_C_DATE, SQL_C_DOUBLE,
    SQL_C_FLOAT, SQL_C_GUID, SQL_C_LONG, SQL_C_NUMERIC, SQL_C_SBIGINT, SQL_C_SHORT, SQL_C_SLONG,
    SQL_C_SS_TIME2, SQL_C_SS_TIMESTAMPOFFSET, SQL_C_SSHORT, SQL_C_STINYINT, SQL_C_TIME,
    SQL_C_TIMESTAMP, SQL_C_TINYINT, SQL_C_TYPE_DATE, SQL_C_TYPE_TIME, SQL_C_TYPE_TIMESTAMP,
    SQL_C_UBIGINT, SQL_C_ULONG, SQL_C_USHORT, SQL_C_UTINYINT, SQL_C_WCHAR, SQL_DATA_AT_EXEC,
    SQL_DEFAULT_PARAM, SQL_HANDLE_DBC, SQL_HANDLE_ENV, SQL_HANDLE_STMT,
    SQL_LEN_DATA_AT_EXEC_OFFSET, SQL_NTS, SQL_NULL_DATA, SQL_NULL_HANDLE, SQL_OV_ODBC3_80,
    SQL_PARAM_INPUT, SQL_SS_UDT, SQL_SS_VECTOR, SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, SQL_VARCHAR,
    SQL_WVARCHAR, SqlHandle, SqlInteger, SqlLen, SqlPointer, SqlSmallInt, SqlSsVectorLayout,
    SqlULen, SqlUSmallInt, SqlWChar,
};
use crate::api::util::{read_utf16, read_utf16_attr, read_utf16_long};
use crate::api::util::{rewrite_param_markers, rewrite_param_markers_reference};
use crate::api::{
    SQLAllocHandle, SQLExecDirectW, SQLFetch, SQLFreeHandle, SQLGetData, SQLNumResultCols,
    SQLSetEnvAttr,
};
use crate::connection::connection_string_parser::parse_connection_string;
use crate::conversion::datetime::{parse_date_literal, parse_datetime_literal, parse_time_literal};
use crate::conversion::fetch_convert::{
    convert_datetime_c, convert_float_c, convert_guid_c, convert_integer_c, is_float_c_target,
    is_integer_c_target, is_typed_c_target,
};
use crate::conversion::numeric::{narrow_i128, parse_numeric_text};
use crate::conversion::param_convert::{DaeTranscode, bound_param_to_rpc};
use crate::conversion::vector::buffer_size as vector_buffer_size;
use crate::handles::dbc::ConnectionState;
use crate::handles::desc::UdtNames;
use crate::handles::{DbcHandle, handle_from_raw};
use crate::params::BoundParam;
use crate::params::conversion_matrix::is_supported_conversion;
use mssql_tds::datatypes::column_values::{
    ColumnValues, SqlDate, SqlDateTime, SqlDateTime2, SqlDateTimeOffset, SqlMoney,
    SqlSmallDateTime, SqlSmallMoney, SqlTime,
};
use mssql_tds::datatypes::decoder::DecimalParts;
use mssql_tds::datatypes::sql_string::{EncodingType, SqlString};
use mssql_tds::fuzz_support::{FuzzPacketReader, create_fuzz_tds_client};
use mssql_tds::message::parameters::rpc_parameters::RpcParameter;
use mssql_tds::token::tokens::SqlCollation;
use std::ffi::c_void;
use std::sync::LazyLock;

/// Drive the `SQLDriverConnect` connection-string state machine, then the
/// redacted re-rendering path on any accepted parse.
pub fn fuzz_connection_string(input: &str) {
    if let Ok((params, _has_warnings)) = parse_connection_string(input) {
        let _ = params.fmt_as_odbc_conn_str();
    }
}

/// Drive ODBC escape-sequence translation and both marker-rewriting phases.
///
/// A hand-written lexer over application-supplied text is exactly the shape
/// fuzzing pays for. Beyond "does not panic", it asserts that translation
/// never invents or loses a parameter marker, that the NOSCAN path is
/// byte-identical to marker rewriting on its own, and that the byte-level
/// marker rewrite and the execution path's `{` shortcut match their
/// `CodeScan` references.
pub fn fuzz_escape_sequences(input: &str) {
    let markers = executable_marker_count(input);

    if let Ok(translated) = translate_escapes(input) {
        // Literal question marks may disappear, e.g. in {encrypt N'?'}.
        assert_eq!(
            executable_marker_count(&translated.sql),
            markers,
            "escape translation changed the marker count: {input:?} -> {:?}",
            translated.sql
        );
    }

    // With NOSCAN on, translation is skipped entirely and the result must match
    // phase 2 run on its own.
    if let Ok((noscan_sql, noscan_count, call)) = translate_and_rewrite(input, true) {
        let (expected, expected_count) = rewrite_param_markers(input);
        assert_eq!(noscan_sql, expected);
        assert_eq!(noscan_count, expected_count);
        assert!(call.is_none());
    }

    let _ = translate_and_rewrite(input, false);
    let _ = describe_text(input);

    assert_eq!(
        rewrite_param_markers(input),
        rewrite_param_markers_reference(input),
        "{input:?}"
    );
    assert_eq!(
        translate_for_execution(input, false, &[true, false]),
        translate_for_execution_reference(input, &[true, false]),
        "{input:?}"
    );
}

/// Drive character→numeric parsing and every downstream narrowing.
pub fn fuzz_numeric_text(input: &str) {
    let Ok(src) = parse_numeric_text(input) else {
        return;
    };
    let _ = src.as_f64();
    let _ = src.is_negative();
    if let Some((v, _dropped)) = src.to_i128_truncating() {
        let _ = narrow_i128::<i64>(v);
        let _ = narrow_i128::<i32>(v);
        let _ = narrow_i128::<i16>(v);
        let _ = narrow_i128::<i8>(v);
        let _ = narrow_i128::<u8>(v);
    }
}

/// Drive the character date / time / datetime literal parsers.
pub fn fuzz_datetime_literal(input: &str) {
    let _ = parse_date_literal(input);
    let _ = parse_time_literal(input);
    let _ = parse_datetime_literal(input);
}

/// Drive the data-at-execution transcoding path (`SQLPutData` buffered value)
/// across the C-type / SQL-type / collation matrix. The bytes are the streamed
/// parameter value; `mode` selects the encoding pairing the same way a bound
/// parameter's declared types would. Pure byte-to-byte transcoding, so any
/// panic here is a real defect on the input-parameter path.
pub fn fuzz_transcode_dae_bytes(input: &[u8], mode: u8) {
    let c_type = if mode & 1 == 0 {
        SQL_C_CHAR
    } else {
        SQL_C_WCHAR
    };
    let sql_type = if mode & 2 == 0 {
        SQL_VARCHAR
    } else {
        SQL_WVARCHAR
    };
    let collation = match (mode >> 2) % 3 {
        0 => SqlCollation {
            col_flags: 0x40, // fUTF8
            ..SqlCollation::default()
        },
        1 => SqlCollation {
            info: 0x0409, // US English LCID -> Windows-1252
            ..SqlCollation::default()
        },
        _ => SqlCollation::default(),
    };
    let transcode = DaeTranscode::new(c_type, sql_type, collation);
    let mut carry = Vec::new();
    let (head, tail) = input.split_at(input.len() / 2);
    let _ = transcode.push(&mut carry, head);
    let _ = transcode.push(&mut carry, tail);
    let _ = transcode.finish(&carry);
}

/// Drive the unsafe UTF-16 buffer readers over a real, bounded slice.
///
/// The slice supplies the backing store, so the pointer is always valid for
/// `units.len()` `SQLWCHAR`s — exactly the invariant the readers' `# Safety`
/// contracts require. Explicit lengths never exceed the slice, and the
/// NUL-terminated (`SQL_NTS`) path is taken only when the buffer actually holds
/// a terminator, so its scan cannot run past the end.
pub fn fuzz_read_utf16(units: &[u16], mode: u8) {
    let ptr: *const SqlWChar = units.as_ptr();
    match mode % 4 {
        0 => {
            let len = SqlSmallInt::try_from(units.len()).unwrap_or(SqlSmallInt::MAX);
            let _ = unsafe { read_utf16(ptr, len) };
        }
        1 => {
            let len = SqlInteger::try_from(units.len()).unwrap_or(SqlInteger::MAX);
            let _ = unsafe { read_utf16_long(ptr, len) };
        }
        2 => {
            let byte_len =
                SqlInteger::try_from(units.len().saturating_mul(2)).unwrap_or(SqlInteger::MAX);
            let _ = unsafe { read_utf16_attr(ptr, byte_len) };
        }
        _ => {
            if units.contains(&0) {
                let _ = unsafe { read_utf16(ptr, SQL_NTS) };
            } else {
                let len = SqlSmallInt::try_from(units.len()).unwrap_or(SqlSmallInt::MAX);
                let _ = unsafe { read_utf16(ptr, len) };
            }
        }
    }
}

/// A forgiving little-endian byte reader. Short reads zero-fill rather than
/// fail, so any input length yields a value and the fuzzer never wastes an
/// execution on a length check.
struct ByteCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn u8(&mut self) -> u8 {
        let b = self.data.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        b
    }

    fn take(&mut self, n: usize) -> Vec<u8> {
        let end = self.pos.saturating_add(n).min(self.data.len());
        let mut v = self.data.get(self.pos..end).unwrap_or(&[]).to_vec();
        self.pos = end;
        v.resize(n, 0);
        v
    }

    fn arr<const N: usize>(&mut self) -> [u8; N] {
        self.take(N).try_into().unwrap_or([0u8; N])
    }

    fn rest(&mut self) -> Vec<u8> {
        let v = self.data.get(self.pos..).unwrap_or(&[]).to_vec();
        self.pos = self.data.len();
        v
    }
}

/// Builds a numeric literal from raw bytes so `DecimalParts::from_string` mostly
/// accepts it, exercising the decimal decode + downstream narrowing.
fn build_decimal(cur: &mut ByteCursor) -> Option<DecimalParts> {
    let ndigits = (cur.u8() % 39) as usize; // 0..=38
    let scale = cur.u8() % 39;
    let mut s = String::new();
    if cur.u8() & 1 == 0 {
        s.push('-');
    }
    for _ in 0..=ndigits {
        s.push(char::from(b'0' + (cur.u8() % 10)));
    }
    let precision = (ndigits as u8 + 1).clamp(1, 38);
    DecimalParts::from_string(&s, precision, scale.min(precision)).ok()
}

/// Selects a realistic fetch-side string encoding. Deliberately excludes
/// `DelayedSet` (a param-staging placeholder that never labels a fetched
/// column) so a manufactured-impossible state can't masquerade as a defect.
fn build_encoding(cur: &mut ByteCursor) -> EncodingType {
    match cur.u8() % 3 {
        0 => EncodingType::Utf8,
        1 => EncodingType::Utf16,
        _ => EncodingType::LcidBased(SqlCollation {
            info: u32::from_le_bytes(cur.arr()),
            lcid_language_id: 0,
            col_flags: cur.u8(),
            sort_id: cur.u8(),
        }),
    }
}

/// Assembles a `ColumnValues` from fuzz bytes, covering the numeric, temporal,
/// money, character, and binary variants the fetch converters actually read.
fn build_column_value(cur: &mut ByteCursor) -> ColumnValues {
    match cur.u8() % 21 {
        0 => ColumnValues::TinyInt(cur.u8()),
        1 => ColumnValues::SmallInt(i16::from_le_bytes(cur.arr())),
        2 => ColumnValues::Int(i32::from_le_bytes(cur.arr())),
        3 => ColumnValues::BigInt(i64::from_le_bytes(cur.arr())),
        4 => ColumnValues::Real(f32::from_le_bytes(cur.arr())),
        5 => ColumnValues::Float(f64::from_le_bytes(cur.arr())),
        6 => ColumnValues::Bit(cur.u8() & 1 == 1),
        7 => build_decimal(cur).map_or(ColumnValues::Null, ColumnValues::Decimal),
        8 => build_decimal(cur).map_or(ColumnValues::Null, ColumnValues::Numeric),
        9 => ColumnValues::Money(SqlMoney {
            lsb_part: i32::from_le_bytes(cur.arr()),
            msb_part: i32::from_le_bytes(cur.arr()),
        }),
        10 => ColumnValues::SmallMoney(SqlSmallMoney {
            int_val: i32::from_le_bytes(cur.arr()),
        }),
        11 => {
            let enc = build_encoding(cur);
            ColumnValues::String(SqlString::new(cur.rest(), enc))
        }
        12 => {
            let days = u32::from_le_bytes(cur.arr()) % 3_652_059;
            SqlDate::create(days).map_or(ColumnValues::Null, ColumnValues::Date)
        }
        13 => ColumnValues::Time(SqlTime {
            time_nanoseconds: u64::from_le_bytes(cur.arr()),
            scale: cur.u8(),
        }),
        14 => ColumnValues::DateTime2(SqlDateTime2 {
            days: u32::from_le_bytes(cur.arr()),
            time: SqlTime {
                time_nanoseconds: u64::from_le_bytes(cur.arr()),
                scale: cur.u8(),
            },
        }),
        15 => ColumnValues::DateTimeOffset(SqlDateTimeOffset {
            datetime2: SqlDateTime2 {
                days: u32::from_le_bytes(cur.arr()),
                time: SqlTime {
                    time_nanoseconds: u64::from_le_bytes(cur.arr()),
                    scale: cur.u8(),
                },
            },
            offset: i16::from_le_bytes(cur.arr()),
        }),
        16 => ColumnValues::DateTime(SqlDateTime {
            days: i32::from_le_bytes(cur.arr()),
            time: u32::from_le_bytes(cur.arr()),
        }),
        17 => ColumnValues::SmallDateTime(SqlSmallDateTime {
            days: u16::from_le_bytes(cur.arr()),
            time: u16::from_le_bytes(cur.arr()),
        }),
        18 => ColumnValues::Bytes(cur.rest()),
        19 => ColumnValues::Uuid(uuid::Uuid::from_bytes(cur.arr())),
        _ => ColumnValues::Null,
    }
}

/// Fixed-width `SQL_C_*` fetch targets offered to the conversion fuzzers. The
/// reachable subset is derived at run time by [`is_typed_c_target`] — the exact
/// predicate `get_data::convert_typed_c` routes on — so the fuzzer tracks
/// production's routing table instead of a parallel list that can fall behind
/// it. A candidate production does not route yet (e.g. `SQL_C_NUMERIC`) is
/// filtered out and becomes reachable for free once a converter for it lands.
const FETCH_TARGET_CANDIDATES: [SqlSmallInt; 24] = [
    // is_integer_c_target: type_rules::is_integer_c_type + SQL_C_BIT
    SQL_C_STINYINT,
    SQL_C_TINYINT,
    SQL_C_UTINYINT,
    SQL_C_SSHORT,
    SQL_C_SHORT,
    SQL_C_USHORT,
    SQL_C_SLONG,
    SQL_C_LONG,
    SQL_C_ULONG,
    SQL_C_SBIGINT,
    SQL_C_UBIGINT,
    SQL_C_BIT,
    // is_float_c_target
    SQL_C_FLOAT,
    SQL_C_DOUBLE,
    // SQL_C_GUID
    SQL_C_GUID,
    // is_datetime_c_target
    SQL_C_TYPE_DATE,
    SQL_C_DATE,
    SQL_C_TYPE_TIME,
    SQL_C_TIME,
    SQL_C_SS_TIME2,
    SQL_C_TYPE_TIMESTAMP,
    SQL_C_TIMESTAMP,
    SQL_C_SS_TIMESTAMPOFFSET,
    // Implemented C type with no fetch converter yet — filtered out below until
    // production starts routing it.
    SQL_C_NUMERIC,
];

/// The routed fixed-width targets, derived once from [`FETCH_TARGET_CANDIDATES`]
/// through the production predicate [`is_typed_c_target`] that `SQLGetData`
/// gates `convert_typed_c` on, so the fuzzed set can't drift from what the
/// driver actually routes.
static ROUTED_FETCH_TARGETS: LazyLock<Vec<SqlSmallInt>> = LazyLock::new(|| {
    FETCH_TARGET_CANDIDATES
        .into_iter()
        .filter(|&t| is_typed_c_target(t))
        .collect()
});

/// Targets the FFI `SQLGetData` loop retrieves columns as: the routed
/// fixed-width set plus the variable-length character and binary targets, so
/// `SQLGetData`'s length and truncation bookkeeping is exercised alongside the
/// fixed-width writers.
static FFI_GETDATA_TARGETS: LazyLock<Vec<SqlSmallInt>> = LazyLock::new(|| {
    let mut targets = ROUTED_FETCH_TARGETS.clone();
    targets.extend_from_slice(&[SQL_C_CHAR, SQL_C_WCHAR, SQL_C_BINARY]);
    targets
});

/// Drive the result-fetch conversion matrix: a decoded column value written to
/// a fixed-width `SQL_C_*` target. Mirrors `get_data::convert_typed_c`'s routing
/// (integer / float / GUID / datetime) by reusing the same `is_typed_c_target`
/// predicate `SQLGetData` routes on. The 64-byte target overtops every fixed C
/// struct (the widest is the 20-byte `SqlSsTimestampoffsetStruct`), and
/// `write_fixed` writes unaligned, so the plain `[u8]` backing is a valid write
/// target. Hunts for arithmetic panics in the numeric narrowing and the
/// calendar/clock extraction math.
pub fn fuzz_fetch_convert(data: &[u8]) {
    let mut cur = ByteCursor::new(data);
    let target = ROUTED_FETCH_TARGETS[(cur.u8() as usize) % ROUTED_FETCH_TARGETS.len()];
    let value = build_column_value(&mut cur);

    let mut buf = [0u8; 64];
    let mut ind: SqlLen = 0;
    let ptr = buf.as_mut_ptr() as SqlPointer;
    let ind_ptr = &mut ind as *mut SqlLen;
    unsafe {
        let _ = if is_integer_c_target(target) {
            convert_integer_c(&value, target, ptr, ind_ptr)
        } else if is_float_c_target(target) {
            convert_float_c(&value, target, ptr, ind_ptr)
        } else if target == SQL_C_GUID {
            convert_guid_c(&value, target, ptr, ind_ptr)
        } else {
            convert_datetime_c(&value, target, ptr, ind_ptr)
        };
    }
}

/// Every C type `params::conversion_matrix::is_supported_conversion` has a row
/// for: the character and binary buffers, the scalar bit/float/GUID spellings,
/// all five date/time C structs, and every `type_rules::is_integer_c_type`
/// variant (including the legacy `SQL_C_TINYINT`/`SQL_C_SHORT`/`SQL_C_LONG`
/// spellings). `sql_type` is drawn independently, so an unsupported pairing
/// falls through `bound_param_to_rpc`'s own unsupported-conversion arm — an
/// unrecognized `sql_type` fails `sql_family`, a recognized one with no matching
/// C type hits the `_ =>` arm. That is the post-bind fallback, not the
/// `is_supported_conversion` gate `SQLBindParameter` applies, which this harness
/// does not drive.
const PARAM_C_TYPES: [SqlSmallInt; 23] = [
    SQL_C_CHAR,
    SQL_C_WCHAR,
    SQL_C_BINARY,
    SQL_C_BIT,
    SQL_C_FLOAT,
    SQL_C_DOUBLE,
    SQL_C_GUID,
    SQL_C_TYPE_DATE,
    SQL_C_TYPE_TIME,
    SQL_C_SS_TIME2,
    SQL_C_TYPE_TIMESTAMP,
    SQL_C_SS_TIMESTAMPOFFSET,
    SQL_C_STINYINT,
    SQL_C_TINYINT,
    SQL_C_UTINYINT,
    SQL_C_SSHORT,
    SQL_C_SHORT,
    SQL_C_USHORT,
    SQL_C_SLONG,
    SQL_C_LONG,
    SQL_C_ULONG,
    SQL_C_SBIGINT,
    SQL_C_UBIGINT,
];

/// Every SQL target `params::conversion_matrix::is_supported_conversion` can
/// reach from a fuzzed C type, derived by scanning the predicate itself rather
/// than a hand-copied list, so a newly implemented conversion is fuzzed the
/// moment the matrix accepts it. `sql_type` is still drawn independently in
/// `fuzz_bound_param`, so an unsupported pairing keeps falling through
/// `bound_param_to_rpc`'s post-bind unsupported-conversion arm (the
/// `sql_family`/`_ =>` rejection), not the `SQLBindParameter` bind-time gate.
static PARAM_SQL_TYPES: LazyLock<Vec<SqlSmallInt>> = LazyLock::new(|| {
    (SqlSmallInt::MIN..=SqlSmallInt::MAX)
        .filter(|&sql_type| {
            PARAM_C_TYPES
                .iter()
                .any(|&c_type| is_supported_conversion(c_type, sql_type))
        })
        .collect()
});

/// Drive the bind-parameter read + convert path (`bound_param_to_rpc`) that
/// `SQLExecute` runs over an application's value and indicator buffers.
///
/// The value buffer is the fuzz input plus trailing zero padding wide enough to
/// cover the widest fixed-width C target the matrix routes (the 20-byte
/// `SqlSsTimestampoffsetStruct`); that padding also guarantees a NUL terminator
/// for the `SQL_NTS` scans, so every in-bounds contract `read_param_value`
/// documents holds and a crash reflects a real conversion defect, not
/// harness-induced UB. The indicator spans the valid lengths plus the
/// out-of-range markers: the data-at-execution and default-parameter markers
/// are refused before the value buffer is read, while a plain negative length
/// is refused only for the character/binary C types and otherwise falls through
/// to a fixed-width struct read that the padding keeps in-bounds.
///
/// The UDT identity is drawn from the same cursor rather than passed as `None`:
/// the conversion consults it first, so a `None` would short-circuit every
/// `SQL_SS_UDT` draw before the value buffer is read. The draw is made only for
/// a `SQL_SS_UDT` `sql_type`, since those bytes otherwise come out of the value
/// buffer for every other type without being used.
///
/// The declaration is then rendered from the converted value, because
/// conversion alone never inspects the name - that is what carries fuzzer bytes
/// into `format_udt_sql_name`'s `]` doubling.
pub fn fuzz_bound_param(data: &[u8]) {
    let mut cur = ByteCursor::new(data);
    let c_type = PARAM_C_TYPES[(cur.u8() as usize) % PARAM_C_TYPES.len()];
    let sql_type = PARAM_SQL_TYPES[(cur.u8() as usize) % PARAM_SQL_TYPES.len()];
    let ind_mode = cur.u8();
    // Reuse an unused indicator bit without shifting existing corpus payloads.
    let long_as_max = ind_mode & 0x80 != 0;
    let column_size = cur.u8() as SqlULen;
    let decimal_digits = SqlSmallInt::from(cur.u8() % 39);
    // Only for a UDT draw: these bytes come out of the value buffer, and every
    // other `sql_type` - the large majority of `PARAM_SQL_TYPES` - would pay
    // for entropy it cannot use.
    let udt = (sql_type == SQL_SS_UDT).then(|| {
        let (cat_len, sch_len) = ((cur.u8() % 24) as usize, (cur.u8() % 24) as usize);
        let catalog = cur.take(cat_len);
        let schema = cur.take(sch_len);
        let type_len = 1 + (cur.u8() % 24) as usize;
        let type_name = cur.take(type_len);
        // Lossy rather than a UTF-8 check, so no draw is wasted on invalid
        // input. A zero-length catalog or schema is deliberately possible: the
        // absent-part branches of the declaration are reached that way.
        UdtNames {
            catalog: String::from_utf8_lossy(&catalog).into_owned(),
            schema: String::from_utf8_lossy(&schema).into_owned(),
            type_name: String::from_utf8_lossy(&type_name).into_owned(),
            tvp_type_name: String::new(),
            assembly_type_name: String::new(),
        }
    });

    let mut value_buf = cur.rest();
    // `SQL_C_BINARY` to `SQL_SS_VECTOR` reads a vector struct whose `data`
    // points at an external float array, so fuzzer bytes in that pointer would
    // make the harness, not the driver, read wild memory. Build the struct
    // around an array this function owns instead, still drawing the dimension,
    // base type, elements and a null data pointer from the input. The value
    // buffer spans the struct-plus-elements length the application declares.
    let mut elements: Vec<f32> = Vec::new();
    if c_type == SQL_C_BINARY && sql_type == SQL_SS_VECTOR {
        let mut bytes = ByteCursor::new(&value_buf);
        let flags = bytes.u8();
        let low = bytes.u8();
        // Mostly a small count so conversions succeed; the raw 16-bit value
        // keeps negative and oversized counts reachable.
        let dimensions = if flags & 0x40 != 0 {
            i16::from_le_bytes([low, bytes.u8()])
        } else {
            i16::from(low) - 2
        };
        elements.extend(bytes.rest().chunks(4).map(|chunk| {
            let mut element = [0u8; 4];
            element[..chunk.len()].copy_from_slice(chunk);
            f32::from_le_bytes(element)
        }));
        let backing = usize::try_from(dimensions).unwrap_or(0);
        if elements.len() < backing {
            elements.resize(backing, 0.0);
        }
        let data = if flags & 0x80 != 0 {
            std::ptr::null_mut()
        } else {
            elements.as_mut_ptr()
        };
        let header = SqlSsVectorLayout {
            dimensions,
            // 2 is not a base type, so the refusal stays reachable.
            base_type: SqlInteger::from(flags % 3),
            data,
        };
        value_buf = vec![0u8; vector_buffer_size(elements.len())];
        // SAFETY: the buffer is at least one struct long; the write is unaligned.
        unsafe {
            value_buf
                .as_mut_ptr()
                .cast::<SqlSsVectorLayout>()
                .write_unaligned(header)
        };
    }
    let fuzz_len = value_buf.len() as SqlLen;
    // Pad past the widest fixed-width C target the matrix now routes -- the
    // 20-byte `SqlSsTimestampoffsetStruct` -- so a struct read from a short fuzz
    // input stays inside the allocation, the same way a conforming application
    // sizes its buffer to the C type. Also guarantees a NUL terminator for the
    // `SQL_NTS` scans and eight readable bytes for the integer reads.
    value_buf.extend_from_slice(&[0u8; 32]);

    let mut ind: SqlLen = match ind_mode % 8 {
        0 => SQL_NULL_DATA,
        1 => SQL_NTS as SqlLen,
        2 => fuzz_len,
        3 => fuzz_len / 2,
        // The remaining arms exercise `read_indicator`'s out-of-range markers.
        // Arms 4-6 return before the value buffer is read: an unstaged
        // data-at-execution indicator (both spellings) and a default-parameter
        // marker. Arm 7's plain negative length is only refused for the
        // character/binary C types; for the fixed-width ones `read_indicator`
        // ignores it and falls through to a struct read the 32-byte padding
        // keeps in-bounds.
        4 => SQL_DATA_AT_EXEC,
        5 => SQL_LEN_DATA_AT_EXEC_OFFSET - (fuzz_len & 0x3f),
        6 => SQL_DEFAULT_PARAM,
        _ => -6 - (fuzz_len & 0x3f),
    };
    let ind_ptr = &mut ind as *mut SqlLen;
    let value_ptr = value_buf.as_mut_ptr() as *mut c_void;

    let param = BoundParam {
        input_output_type: SQL_PARAM_INPUT,
        c_type,
        sql_type,
        column_size,
        decimal_digits,
        app_precision: 0,
        app_scale: 0,
        app_datetime_interval_code: None,
        sql_datetime_interval_code: None,
        parameter_value_ptr: value_ptr,
        buffer_length: fuzz_len,
        strlen_or_ind_ptr: ind_ptr,
        octet_length_ptr: ind_ptr,
    };
    // `bound_param_to_value_with_outcome` consults the identity before it reads
    // the value buffer, so passing `None` would make every `SQL_SS_UDT` draw
    // return `MissingUdtTypeName` and leave the UDT arm - the `SqlType::Udt`
    // construction and the binary payload pass-through behind it - unfuzzed.
    let Ok((rpc, _)) =
        (unsafe { bound_param_to_rpc("@P1".to_string(), &param, udt.as_ref(), long_as_max) })
    else {
        return;
    };
    // Conversion alone never inspects the name: `udt_type_name` only checks
    // that the type name is non-empty, and both `UdtTypeName::validate` and
    // the declaration formatter live past this point. Rendering the
    // declaration is what puts fuzzer bytes through `format_udt_sql_name`'s
    // `]` doubling - the injection-relevant escaping, which nothing else
    // fuzzes. (`UdtTypeName::validate`'s 255-UTF-16-unit bound stays out of
    // reach from this crate: it runs at serialization time inside mssql-tds,
    // so fuzzing it belongs in that crate's targets, not here.)
    let Ok(value) = rpc.get_value() else {
        return;
    };
    let _ = RpcParameter::get_sql_name(value, None);
}

/// Drive the real ODBC result path end to end — `SQLExecDirectW` → `SQLFetch` →
/// `SQLGetData` — over a fuzzer-controlled TDS response stream.
///
/// A fresh ENV+DBC is built per call through the crate's own handle allocators,
/// then an in-memory `TdsClient` reading `data` (via `mssql-tds`'s
/// [`create_fuzz_tds_client`]) is installed as the connection — the same seam
/// [`crate::test_support::connect_mock_server`] uses, minus the socket. The
/// driver then executes a fixed batch (the text is irrelevant; the mock
/// transport replays `data` as the server's answer regardless) and walks every
/// row and column, so the fuzzer explores the whole COLMETADATA → ROW → convert
/// pipeline the way a hostile or corrupt server would feed it.
///
/// This crosses the `extern "C"` boundary the shipped driver exposes. Each
/// `SQL*` body is wrapped in `ffi_entry!`, which converts a Rust panic into
/// `SQL_ERROR` so it never unwinds into C; a genuine memory error is still
/// caught by the sanitizer, an unbounded read by the timeout, and a runaway
/// allocation by the RSS limit. Fresh handles per call keep every crash
/// reproducible from a single input rather than depending on residue from an
/// earlier one.
pub fn fuzz_ffi_execute(data: &[u8]) {
    if data.len() > 4096 {
        return;
    }
    let Some((&getdata_sel, server_bytes)) = data.split_first() else {
        return;
    };
    let target_type = FFI_GETDATA_TARGETS[getdata_sel as usize % FFI_GETDATA_TARGETS.len()];

    let mut env: SqlHandle = SQL_NULL_HANDLE;
    if unsafe { SQLAllocHandle(SQL_HANDLE_ENV, SQL_NULL_HANDLE, &mut env) } != SQL_SUCCESS {
        return;
    }
    unsafe {
        SQLSetEnvAttr(
            env,
            SQL_ATTR_ODBC_VERSION,
            SQL_OV_ODBC3_80 as usize as SqlPointer,
            0 as SqlInteger,
        );
    }

    let mut dbc: SqlHandle = SQL_NULL_HANDLE;
    if unsafe { SQLAllocHandle(SQL_HANDLE_DBC, env, &mut dbc) } == SQL_SUCCESS {
        install_fuzz_client(dbc, server_bytes);
        run_exec_fetch(dbc, target_type);
        unsafe { SQLFreeHandle(SQL_HANDLE_DBC, dbc) };
    }
    unsafe { SQLFreeHandle(SQL_HANDLE_ENV, env) };
}

/// Installs an in-memory, already-connected `TdsClient` over `server_bytes` on
/// `dbc`, so the execute path reads its response from the fuzz input instead of
/// a socket.
fn install_fuzz_client(dbc: SqlHandle, server_bytes: &[u8]) {
    let client = create_fuzz_tds_client(FuzzPacketReader::from_data(server_bytes), 4096);
    let dbc_ref = unsafe { handle_from_raw::<DbcHandle>(dbc) };
    let Ok(mut state) = dbc_ref.inner.lock() else {
        return;
    };
    state.wire.install(client);
    state.connection_state = ConnectionState::Connected;
}

/// Allocates a statement, executes a fixed batch, and drains every row/column
/// through `SQLGetData`. Row and column counts are capped so a fuzzed
/// COLMETADATA can't turn one input into an unbounded walk; the mock transport
/// EOFs when `server_bytes` runs out, which ends the fetch loop on its own.
fn run_exec_fetch(dbc: SqlHandle, target_type: SqlSmallInt) {
    let mut stmt: SqlHandle = SQL_NULL_HANDLE;
    if unsafe { SQLAllocHandle(SQL_HANDLE_STMT, dbc, &mut stmt) } != SQL_SUCCESS {
        return;
    }

    let query: Vec<SqlWChar> = "SELECT 1".encode_utf16().collect();
    let query_len = SqlInteger::try_from(query.len()).unwrap_or(SqlInteger::MAX);
    let rc = unsafe { SQLExecDirectW(stmt, query.as_ptr(), query_len) };
    if rc == SQL_SUCCESS || rc == SQL_SUCCESS_WITH_INFO {
        let mut ncols: SqlSmallInt = 0;
        if unsafe { SQLNumResultCols(stmt, &mut ncols) } == SQL_SUCCESS {
            let cols = ncols.clamp(0, 64) as SqlUSmallInt;
            let mut buf = [0u8; 256];
            for _ in 0..128 {
                let fetch_rc = unsafe { SQLFetch(stmt) };
                if fetch_rc != SQL_SUCCESS && fetch_rc != SQL_SUCCESS_WITH_INFO {
                    break;
                }
                for col in 1..=cols {
                    let mut ind: SqlLen = 0;
                    let _ = unsafe {
                        SQLGetData(
                            stmt,
                            col,
                            target_type,
                            buf.as_mut_ptr() as SqlPointer,
                            buf.len() as SqlLen,
                            &mut ind,
                        )
                    };
                }
            }
        }
    }

    unsafe { SQLFreeHandle(SQL_HANDLE_STMT, stmt) };
}
