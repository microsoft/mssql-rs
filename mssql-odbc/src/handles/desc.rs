// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Descriptor header/record data model (ARD/APD/IRD/IPD).
//!
//! One shared record shape (`DescRecord`) and header shape (`DescHeader`)
//! serve all four descriptor kinds, mirroring msodbcsql's common
//! `GENDESCTAG` header / `cpbaseTag` record bases plus kind-specific
//! validation in `SQLGetDescFieldW`/`SQLSetDescFieldW`
//! (`Sql/Ntdbms/sqlncli/odbc/sqlcdesc.cpp`) rather than four parallel record
//! types. [`classify_field`] is that validation, collapsed into one table so
//! the get/set entry points share a single source of truth for which fields
//! apply to which kind.
//!
//! Scope note: IRD/IPD records are populated from the driver's own live
//! metadata sources, not read independently of them:
//! `api::ird::populate_ird` rewrites the IRD from `column_metadata` after
//! every execute and `SQLMoreResults` advance (AB#47437), using the exact
//! field-mapping functions `SQLDescribeColW`/`SQLColAttributeW` already use,
//! so the three cannot disagree for the same column; `describe_param.rs`'s
//! `refine_ipd` does the equivalent for IPD from `SQLDescribeParam`'s
//! server-described `parameter_metadata`, overriding whatever
//! `SQLBindParameter` guessed at bind time. One deliberate, narrow gap
//! remains: the IRD is not reset to empty when a cursor closes
//! (`SQLCloseCursor`/`SQLFreeStmt(SQL_CLOSE)`/`SQLMoreResults`'s
//! batch-end/error arms) — see `api::ird::populate_ird`'s doc comment for
//! why this is safe in practice. Catalog-style descriptive fields
//! (`SQL_DESC_LABEL`, `TABLE_NAME`/`CATALOG_NAME`/`SCHEMA_NAME`,
//! `LITERAL_PREFIX`/`SUFFIX`, `LOCAL_TYPE_NAME`, `TYPE_NAME`, `SEARCHABLE`,
//! `UPDATABLE`, `AUTO_UNIQUE_VALUE`, `FIXED_PREC_SCALE`, `UNSIGNED`,
//! `NUM_PREC_RADIX`, `DISPLAY_SIZE`) remain out of scope here:
//! they stay answerable via the already-implemented `SQLColAttributeW`
//! (`api::col_attribute`) alone, deliberately not duplicated into descriptor
//! storage, since nothing above needs them to close the ARD/APD/IRD/IPD
//! binding-and-metadata gap this module used to describe. `CASE_SENSITIVE`
//! is the exception: the IRD stores it per record (AB#52302).
//! Native JSON's fixed descriptive fields are shared with SQLColAttribute
//! and answered directly by SQLGetDescField without per-record storage.
//!
//! The header fields ODBC defines as *aliases* of statement attributes are the
//! only storage for those attributes (AB#48943, AB#49060):
//!
//! | Header field | Attribute (descriptor) |
//! | --- | --- |
//! | `SQL_DESC_ARRAY_SIZE` | `SQL_ATTR_ROW_ARRAY_SIZE` (ARD), `SQL_ATTR_PARAMSET_SIZE` (APD) |
//! | `SQL_DESC_BIND_TYPE` | `SQL_ATTR_ROW_BIND_TYPE` (ARD), `SQL_ATTR_PARAM_BIND_TYPE` (APD) |
//! | `SQL_DESC_BIND_OFFSET_PTR` | `SQL_ATTR_ROW_BIND_OFFSET_PTR` (ARD), `SQL_ATTR_PARAM_BIND_OFFSET_PTR` (APD) |
//! | `SQL_DESC_ARRAY_STATUS_PTR` | `SQL_ATTR_ROW_OPERATION_PTR` (ARD), `SQL_ATTR_PARAM_OPERATION_PTR` (APD), `SQL_ATTR_ROW_STATUS_PTR` (IRD), `SQL_ATTR_PARAM_STATUS_PTR` (IPD) |
//! | `SQL_DESC_ROWS_PROCESSED_PTR` | `SQL_ATTR_ROWS_FETCHED_PTR` (IRD), `SQL_ATTR_PARAMS_PROCESSED_PTR` (IPD) |
//!
//! `set_stmt_attr::header_alias` maps each attribute to its owning descriptor
//! (the *effective* ARD/APD, or the statement's own IRD/IPD), so an ARD/APD
//! association swaps the values, as msodbcsql's `lpstmt->pARD`/`pAPD` does.
//! Validation stays per attribute, as in msodbcsql's `IsSetStmtOptionValid`.
//! `SQL_ROWSET_SIZE` is not an alias but is ARD-resident in msodbcsql
//! (`ADTag::dwRowSetSize`), so it lives here as [`DescHeader::rowset_size`].
//!
//! The IRD/IPD rows are easy to misread: msodbcsql writes
//! `lpstmt->rgfArrayStatus` / `lpstmt->cmdp.pRowsProcessed`, but both fields
//! are declared in `GENDESCTAG` and reached by inheritance
//! (`tagSTMT : IRDTag`, `cmdp : IPDTag`), so they are the IRD/IPD headers.
//!
//! The equivalent *record*-side gap — `SQLBindCol` storing bindings
//! somewhere other than the ARD, invisible to a column bound purely through
//! `SQLSetDescFieldW` — is resolved: the ARD's own records (`ColumnBinding`'s
//! `write_to_record`/`from_record`, `bind_col.rs`) are now the single
//! storage `SQLBindCol` and `SQLFetchScroll` share, and the equivalent
//! APD/IPD pairing for `SQLBindParameter`/execute (`BoundParam`'s
//! `write_to_records`/`from_records`, `bind_param.rs`/`exec_common.rs`) closes
//! the same gap for parameters. `SQLGetDescRecW`/`SQLSetDescRec`
//! (`api::get_desc_rec.rs`/`api::set_desc_rec.rs`) round out the descriptor
//! API surface over this same storage, reusing `set_desc_field.rs`'s own
//! field setters so the bulk and single-field APIs cannot diverge.
//! `SQLSetDescRec` has no `W`/`A` split (its arguments carry no character
//! data), unlike `SQLGetDescRecW`'s `Name` output.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::Mutex;

use super::dbc::DbcState;
use super::stmt::{STMT_STATE_EXEC_STARTED, STMT_STATE_FETCH_IN_PROGRESS};
use super::{DbcHandle, HandleType, HasObjectType, StmtHandle, handle_from_raw};
use crate::api::odbc_types::{
    SQL_BIND_BY_COLUMN, SQL_C_DEFAULT, SQL_CA_SS_CATALOG_NAME, SQL_CA_SS_DATA_CLASSIFICATION,
    SQL_CA_SS_DATA_CLASSIFICATION_VERSION, SQL_CA_SS_SCHEMA_NAME, SQL_CA_SS_TYPE_NAME,
    SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME, SQL_CA_SS_UDT_CATALOG_NAME, SQL_CA_SS_UDT_SCHEMA_NAME,
    SQL_CA_SS_UDT_TYPE_NAME, SQL_DESC_ALLOC_AUTO, SQL_DESC_ALLOC_TYPE, SQL_DESC_ALLOC_USER,
    SQL_DESC_ARRAY_SIZE, SQL_DESC_ARRAY_STATUS_PTR, SQL_DESC_BIND_OFFSET_PTR, SQL_DESC_BIND_TYPE,
    SQL_DESC_CASE_SENSITIVE, SQL_DESC_CONCISE_TYPE, SQL_DESC_COUNT, SQL_DESC_DATA_PTR,
    SQL_DESC_DATETIME_INTERVAL_CODE, SQL_DESC_INDICATOR_PTR, SQL_DESC_LENGTH, SQL_DESC_NAME,
    SQL_DESC_NULLABLE, SQL_DESC_OCTET_LENGTH, SQL_DESC_OCTET_LENGTH_PTR, SQL_DESC_PARAMETER_TYPE,
    SQL_DESC_PRECISION, SQL_DESC_ROWS_PROCESSED_PTR, SQL_DESC_SCALE, SQL_DESC_TYPE,
    SQL_DESC_UNNAMED, SQL_ERROR, SQL_NULLABLE, SQL_PARAM_INPUT, SQL_ROWSET_SIZE_DEFAULT,
    SQL_SUCCESS, SqlInteger, SqlLen, SqlPointer, SqlReturn, SqlSmallInt, SqlULen, SqlUSmallInt,
};
use crate::api::sqlstate::{ERR_FUNCTION_SEQUENCE, SQLSTATE_HY000, post_diag};
use crate::error::{DiagRecord, DiagRecords, HasDiagnostics, free_errors, post_sql_error};
use tracing::error;

/// The five descriptor shapes this driver constructs: the four
/// automatically-allocated implicit descriptors owned by every statement
/// (application/implementation row/parameter), plus the generic explicit
/// application descriptor allocated by `SQLAllocHandle(SQL_HANDLE_DESC, ...)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DescKind {
    AppRow,
    AppParam,
    ImpRow,
    ImpParam,
    /// An explicitly-allocated application descriptor. Unlike `AppRow`/
    /// `AppParam`, it has no fixed row-or-parameter role: a single explicit
    /// descriptor can be associated as one statement's ARD and another's APD
    /// at the same time (`SQLSetStmtAttrW`), so it cannot be tagged with
    /// either role at allocation time. Behaves identically to `AppRow`/
    /// `AppParam` for field classification — msodbcsql tags all three the
    /// same generic `SQL_HANDLE_AD` (`sqlcdesc.cpp:5891`), since ARD and APD
    /// were never a behaviorally distinct pair to begin with.
    Ad,
}

impl DescKind {
    /// `true` for descriptors an application binds directly (the two
    /// implicit application descriptors, ARD/APD, plus any explicit
    /// descriptor); `false` for the driver-owned implementation descriptors
    /// (IRD/IPD). msodbcsql calls this shape `AD` since all three share one
    /// record layout (`sqlsrv.h:1546-1557`).
    pub(crate) fn is_application(self) -> bool {
        matches!(self, DescKind::AppRow | DescKind::AppParam | DescKind::Ad)
    }
}

/// Descriptor handle.
#[derive(Debug)]
pub(crate) struct DescHandle {
    pub(crate) object_type: HandleType,
    pub(crate) kind: DescKind,
    /// `SQL_DESC_ALLOC_TYPE`: `SQL_DESC_ALLOC_AUTO` for the four implicit
    /// descriptors, `SQL_DESC_ALLOC_USER` for one allocated by
    /// `SQLAllocHandle(SQL_HANDLE_DESC, ...)`. Mirrored into
    /// `DescState::header::alloc_type` for the `SQLGetDescFieldW`-visible
    /// copy; kept here too, outside `inner`, so lifecycle code (association,
    /// free) can tell implicit and explicit descriptors apart without a lock.
    /// Sound as a plain field because the value is fixed at construction and
    /// `SQL_DESC_ALLOC_TYPE` is permanently read-only (`classify_field`), so
    /// the two copies can never diverge.
    pub(crate) alloc_type: SqlSmallInt,
    /// Back-pointer to the owning DBC. Every descriptor has one — including
    /// the four implicit descriptors, owned by their statement's parent DBC.
    /// It is what
    /// `SQLSetStmtAttrW(SQL_ATTR_APP_ROW_DESC/APP_PARAM_DESC)` compares
    /// against the target statement's own `parent_dbc` (HY024 on mismatch),
    /// and what `SQLFreeHandle(SQL_HANDLE_DESC)` uses to find every statement
    /// that might currently have this descriptor as its active ARD/APD.
    /// IPD definition changes also use it to find the owning statement. Set
    /// once at construction, never mutated — same soundness rationale as
    /// `StmtHandle::parent_dbc`.
    pub(crate) parent_dbc: *mut c_void,
    pub(crate) inner: Mutex<DescState>,
}

/// Header fields common to every descriptor (`RecNumber == 0` in
/// `SQLGetDescFieldW`/`SQLSetDescFieldW`). Validity per kind is gated by
/// [`classify_field`], not by field presence here — mirrors msodbcsql's
/// shared `GENDESCTAG` (`sqlsrv.h:1167-1178`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DescHeader {
    /// `SQL_DESC_ALLOC_TYPE`, mirrored from [`DescHandle::alloc_type`] at
    /// construction (see that field's doc comment for why the value lives in
    /// both places). Always read-only through `SQLSetDescFieldW`
    /// (`classify_field`).
    pub(crate) alloc_type: SqlSmallInt,
    /// `SQL_DESC_ARRAY_SIZE`. ARD/APD only.
    pub(crate) array_size: SqlULen,
    /// `SQL_DESC_ARRAY_STATUS_PTR`. All kinds.
    pub(crate) array_status_ptr: SqlPointer,
    /// `SQL_DESC_BIND_OFFSET_PTR`. ARD/APD only.
    pub(crate) bind_offset_ptr: SqlPointer,
    /// `SQL_DESC_BIND_TYPE`. ARD/APD only. Pointer-width like msodbcsql's
    /// `ADTag::dwBindType` (`SIZE_T`); only the descriptor read narrows it.
    pub(crate) bind_type: SqlULen,
    /// `SQL_DESC_ROWS_PROCESSED_PTR`. IRD/IPD only.
    pub(crate) rows_processed_ptr: SqlPointer,
    /// `SQL_ROWSET_SIZE` (ODBC 2.x `SQLExtendedFetch` rowset size). ARD/APD
    /// only; no `SQL_DESC_*` field exposes it. Separate from `array_size`, as
    /// msodbcsql's `dwRowSetSize` is. Stored and reported, never consumed.
    pub(crate) rowset_size: SqlULen,
}

impl DescHeader {
    /// `SQL_DESC_BIND_TYPE` as `SQLGetDescFieldW` reports it: the low 32 bits,
    /// matching msodbcsql's `GetADHeaderField` (`(SDWORD)fDesc`).
    pub(crate) fn bind_type_as_desc_field(&self) -> SqlInteger {
        // Deliberate truncation.
        self.bind_type as u32 as SqlInteger
    }
}

impl Default for DescHeader {
    fn default() -> Self {
        Self {
            alloc_type: SQL_DESC_ALLOC_AUTO,
            array_size: SQL_ROWSET_SIZE_DEFAULT,
            array_status_ptr: std::ptr::null_mut(),
            bind_offset_ptr: std::ptr::null_mut(),
            bind_type: SQL_BIND_BY_COLUMN,
            rows_processed_ptr: std::ptr::null_mut(),
            rowset_size: SQL_ROWSET_SIZE_DEFAULT,
        }
    }
}

/// One descriptor record (`RecNumber >= 1`), 1-based within a descriptor.
/// Shared shape across all four kinds; a field's validity for a given kind
/// is gated by [`classify_field`], mirroring msodbcsql's shared `cpbaseTag`
/// record base (`sqlsrv.h:1146-1165`) plus kind-specific validation rather
/// than four separate record types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DescRecord {
    /// `SQL_DESC_CONCISE_TYPE`. `SQL_DESC_TYPE` (verbose) is derived from
    /// this plus `datetime_interval_code` for the datetime/interval families;
    /// every other type reports the same value for both fields.
    pub(crate) concise_type: SqlSmallInt,
    /// `SQL_DESC_DATETIME_INTERVAL_CODE`. Zero when not a datetime/interval type.
    pub(crate) datetime_interval_code: SqlSmallInt,
    /// `SQL_DESC_LENGTH`.
    pub(crate) length: SqlULen,
    /// `SQL_DESC_OCTET_LENGTH`.
    pub(crate) octet_length: SqlLen,
    /// `SQL_DESC_PRECISION`.
    pub(crate) precision: SqlSmallInt,
    /// `SQL_DESC_SCALE`.
    pub(crate) scale: SqlSmallInt,
    /// `SQL_DESC_NULLABLE`. IRD/IPD only; always get-only.
    pub(crate) nullable: SqlSmallInt,
    /// `SQL_DESC_NAME`. IRD/IPD only; writable on IPD only.
    pub(crate) name: String,
    /// `SQL_DESC_PARAMETER_TYPE`. IPD only. (`SQL_DESC_UNNAMED` is derived
    /// from `name` on read — `SQL_UNNAMED` iff `name` is empty — rather than
    /// stored redundantly.)
    pub(crate) parameter_type: SqlSmallInt,
    /// `SQL_DESC_DATA_PTR`. ARD/APD only: the application buffer address.
    /// Opaque to this module — never dereferenced here, only by the eventual
    /// bind/execute consumer (AB#47437).
    pub(crate) data_ptr: SqlPointer,
    /// `SQL_DESC_INDICATOR_PTR`. ARD/APD only. Opaque, see `data_ptr`.
    pub(crate) indicator_ptr: SqlPointer,
    /// `SQL_DESC_OCTET_LENGTH_PTR`. ARD/APD only. Opaque, see `data_ptr`.
    pub(crate) octet_length_ptr: SqlPointer,
    /// Whether an application value binding has been established for this
    /// record. Unlike `data_ptr`, this remains true for a null DAE token.
    pub(crate) data_bound: bool,
    /// IPD only: set when the application has itself written this record's
    /// type/size (`SQL_DESC_CONCISE_TYPE`/`TYPE`, `DATETIME_INTERVAL_CODE`,
    /// `LENGTH`, `OCTET_LENGTH`, `PRECISION` or `SCALE`) via
    /// `SQLBindParameter` or `SQLSetDescField`/`SQLSetDescRec` — never by
    /// `describe_param.rs`'s own `refine_ipd`, which writes these same
    /// fields directly and bypasses this flag entirely. Distinguishes "the
    /// application chose this" from "a previous `SQLDescribeParam` filled
    /// this in" so `refine_ipd` can refresh what it previously auto-filled
    /// (e.g. across a re-`SQLPrepare`) while never overriding an explicit
    /// bind — `concise_type != 0` alone can't tell the two apart, since
    /// `refine_ipd`'s own write leaves it non-zero too.
    pub(crate) explicitly_bound: bool,
    /// `SQL_CA_SS_*` type identity fields. IPD only, and relevant to UDT and
    /// TVP parameters, so it is boxed rather than costing multiple strings on
    /// every record of every descriptor.
    ///
    /// `Arc`, not `Box`: `parameter_definition` snapshots this for the
    /// before/after comparison that decides whether a prepared handle is
    /// stale, and `refine_ipd` takes that snapshot twice per record on every
    /// cache-served describe. Deep-copying the names there cost O(N^2) string
    /// allocations across a describe-all pass; sharing makes each snapshot a
    /// refcount bump. Writers use `Arc::make_mut`, so a record
    /// whose identity is also held by a live snapshot is copied once, on
    /// write, rather than on every read.
    pub(crate) udt_names: Option<Arc<UdtNames>>,
    /// IPD only: which wire-name fields the application set through
    /// `SQLSetDescField`, as opposed to `refine_ipd` auto-filling them from the
    /// server's `suggested_user_type_*` columns. Plays the same role for user
    /// type names that `explicitly_bound` plays for the type/size.
    ///
    /// Per field, not one flag for the record: catalog, schema, and both
    /// type-name aliases are independently writable, so a single bit cannot
    /// express "the application chose the schema, the server still owns the
    /// type name".
    /// Collapsing them let a re-`SQLPrepare` preserve a stale server-filled
    /// type name because the application had written only the schema, and let
    /// a describe overwrite a catalog the application had set.
    ///
    /// `assembly_type_name` has no entry: it never reaches the wire, no
    /// describe supplies it, and writing it must not claim the identity.
    pub(crate) udt_name_claimed: UdtNameClaims,
    /// `SQL_CA_SS_VECTOR_DIMENSION`. IRD: the column's dimensions. IPD: 0
    /// until set or executed, like msodbcsql's `vecDimension`; it never
    /// changes the parameter declaration, which comes from the bound shape.
    pub(crate) vector_dimension: u16,
    /// `SQL_DESC_CASE_SENSITIVE`. IRD only: the result column's case bit as
    /// `SQLColAttribute` reports it, msodbcsql's `fFlags.fCaseSensitive`
    /// (`GetIRDField`, `sqlcdesc.cpp:6418`).
    pub(crate) case_sensitive: bool,
}

/// Which wire-name fields the application claimed.
///
/// Catalog/schema are shared aliases, but UDT and TVP type names are distinct.
/// An unclaimed field stays the server's to supply and to refresh; a claimed
/// one survives both a describe and the prepare-time clear.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UdtNameClaims {
    pub(crate) catalog: bool,
    pub(crate) schema: bool,
    pub(crate) type_name: bool,
    pub(crate) tvp_type_name: bool,
}

impl UdtNameClaims {
    /// True when the application has claimed no wire part, so the whole
    /// identity is still the server's to supply.
    pub(crate) fn none(&self) -> bool {
        !self.catalog && !self.schema && !self.type_name && !self.tvp_type_name
    }
}

/// The server-side identity an application supplies for a UDT or TVP parameter.
///
/// Only the type name is required; SQL Server resolves an unqualified name
/// against the current database and default schema. Catalog and schema are
/// shared by the UDT and TVP aliases; their type names are separate in
/// msodbcsql. `assembly_type_name` is stored and echoed back but never sent:
/// the parameter `TYPE_INFO` has no field for it (`CRPCPolicy::WriteUDTHeader`
/// writes three name parts), unlike the `UDT_INFO` in `COLMETADATA`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UdtNames {
    pub(crate) catalog: String,
    pub(crate) schema: String,
    pub(crate) type_name: String,
    pub(crate) tvp_type_name: String,
    pub(crate) assembly_type_name: String,
}

/// SQL-side inputs to the prepared declaration, compared only during IPD writes.
#[derive(Debug, Clone)]
pub(crate) struct ParameterDefinition {
    direction: SqlSmallInt,
    sql_type: SqlSmallInt,
    length: SqlULen,
    precision: SqlSmallInt,
    scale: SqlSmallInt,
    /// Catalog/schema/type of a UDT or TVP, which `sp_executesql` spells out in the
    /// declaration and so must invalidate a materialized handle when it
    /// changes. The assembly-qualified name is excluded: it never reaches the
    /// wire, so rewriting it cannot change the prepared text.
    ///
    /// Shares the record's `Arc` rather than copying the names: this snapshot
    /// is taken twice per record on every cache-served describe, so cloning
    /// made the comparison itself the allocation cost it was meant to avoid.
    /// `PartialEq` still compares the names by value, so a record whose
    /// identity was replaced compares unequal even if the new `Arc` happens
    /// to hold the same strings.
    udt: Option<Arc<UdtNames>>,
}

impl PartialEq for ParameterDefinition {
    /// Compares the relevant type name for this SQL type, never the other
    /// alias or `assembly_type_name`: neither reaches the declaration, so
    /// rewriting either must not orphan a prepared handle.
    ///
    /// Pointer equality is checked first only as a fast path for the common
    /// case where both snapshots share one `Arc`; the value comparison behind
    /// it is what decides.
    fn eq(&self, other: &Self) -> bool {
        if self.direction != other.direction
            || self.sql_type != other.sql_type
            || self.length != other.length
            || self.precision != other.precision
            || self.scale != other.scale
        {
            return false;
        }
        match (&self.udt, &other.udt) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                Arc::ptr_eq(a, b)
                    || (a.catalog == b.catalog
                        && a.schema == b.schema
                        && match self.sql_type {
                            crate::api::odbc_types::SQL_SS_UDT => a.type_name == b.type_name,
                            crate::api::odbc_types::SQL_SS_TABLE => {
                                a.tvp_type_name == b.tvp_type_name
                            }
                            _ => true,
                        })
            }
            _ => false,
        }
    }
}

impl Eq for ParameterDefinition {}

impl DescRecord {
    pub(crate) fn parameter_definition(&self) -> ParameterDefinition {
        use crate::api::odbc_types::{
            SQL_BIGINT, SQL_BINARY, SQL_BIT, SQL_CHAR, SQL_DECIMAL, SQL_DOUBLE, SQL_FLOAT,
            SQL_GUID, SQL_INTEGER, SQL_LONGVARBINARY, SQL_LONGVARCHAR, SQL_NUMERIC, SQL_REAL,
            SQL_SMALLINT, SQL_SS_TIME2, SQL_SS_TIMESTAMPOFFSET, SQL_TINYINT, SQL_TYPE_DATE,
            SQL_TYPE_TIME, SQL_TYPE_TIMESTAMP, SQL_VARBINARY, SQL_VARCHAR, SQL_WCHAR,
            SQL_WLONGVARCHAR, SQL_WVARCHAR,
        };
        let (length, precision, scale) = match self.concise_type {
            SQL_CHAR | SQL_VARCHAR | SQL_LONGVARCHAR | SQL_WCHAR | SQL_WVARCHAR
            | SQL_WLONGVARCHAR | SQL_BINARY | SQL_VARBINARY | SQL_LONGVARBINARY => {
                (self.length, 0, 0)
            }
            SQL_NUMERIC | SQL_DECIMAL => (0, self.precision, self.scale),
            SQL_BIGINT | SQL_BIT | SQL_TINYINT | SQL_SMALLINT | SQL_INTEGER | SQL_REAL
            | SQL_FLOAT | SQL_DOUBLE | SQL_GUID | SQL_TYPE_DATE => (0, 0, 0),
            // datetime_metadata always declares scale 7; the application scale
            // controls conversion validation, not time/datetime2/offset SQL.
            SQL_TYPE_TIME | SQL_TYPE_TIMESTAMP | SQL_SS_TIME2 | SQL_SS_TIMESTAMPOFFSET => (0, 0, 0),
            // Special types can encode dimensions or other SQL shape here.
            _ => (self.length, self.precision, self.scale),
        };
        ParameterDefinition {
            direction: self.parameter_type,
            sql_type: self.concise_type,
            length,
            precision,
            scale,
            // Only the wire parts relevant to this structured SQL type, and only on a record that actually
            // declares a UDT or TVP: the concise type says so, and a type name is
            // present. The `SQL_CA_SS_UDT_*` fields are writable on any IPD
            // record (`classify_field` gates on kind, not type), so without
            // the first test a UDT name on an `int` marker would orphan a
            // materialized prepared handle for text the declaration never
            // contains. Without the second, a record holding only a catalog,
            // schema or the echo-only assembly name would do the same - none
            // of those declare a type, and `udt_type_name` refuses to execute
            // such a record at all (`ERR_MISSING_UDT_TYPE_NAME`).
            //
            // "Has a wire identity" is a non-empty type name, the same test
            // the corresponding UDT/TVP builder applies before an execute: a
            // record holding only a catalog or schema declares nothing. Once a
            // type name is present the catalog and schema travel with it, so
            // changing either still invalidates.
            udt: self
                .udt_names
                .as_ref()
                .filter(|names| match self.concise_type {
                    crate::api::odbc_types::SQL_SS_UDT => !names.type_name.is_empty(),
                    crate::api::odbc_types::SQL_SS_TABLE => !names.tvp_type_name.is_empty(),
                    _ => false,
                })
                .map(Arc::clone),
        }
    }

    /// A freshly grown record's defaults, keyed by descriptor kind. Mirrors
    /// msodbcsql's `FastSetADRecDefaults` (`fCType = SQL_C_DEFAULT`,
    /// `sqlcdesc.cpp:136-148`) and `FastSetIPDRecDefaults`
    /// (`fParamType = SQL_PARAM_INPUT`, `fParamNullable = SQL_NULLABLE`,
    /// `sqlcdesc.cpp:155-168`). IRD has no analogous default-fill helper in
    /// msodbcsql since it is always populated from result metadata rather
    /// than grown by an application `SQL_DESC_COUNT` write; a freshly grown
    /// IRD record here is simply zeroed, matching an unpopulated column.
    pub(crate) fn default_for(kind: DescKind) -> Self {
        let (concise_type, parameter_type, nullable) = match kind {
            DescKind::AppRow | DescKind::AppParam | DescKind::Ad => (SQL_C_DEFAULT, 0, 0),
            DescKind::ImpParam => (0, SQL_PARAM_INPUT, SQL_NULLABLE),
            DescKind::ImpRow => (0, 0, SQL_NULLABLE),
        };
        Self {
            concise_type,
            datetime_interval_code: 0,
            length: 0,
            octet_length: 0,
            precision: 0,
            scale: 0,
            nullable,
            name: String::new(),
            parameter_type,
            data_ptr: std::ptr::null_mut(),
            indicator_ptr: std::ptr::null_mut(),
            octet_length_ptr: std::ptr::null_mut(),
            data_bound: false,
            explicitly_bound: false,
            udt_names: None,
            udt_name_claimed: UdtNameClaims::default(),
            vector_dimension: 0,
            case_sensitive: false,
        }
    }

    /// msodbcsql's `SetTypeDefaults` (`sqlcdesc.cpp:12344`) for an
    /// application descriptor record, applied by `SQLBindCol`,
    /// `SQLBindParameter` and a `SQL_DESC_TYPE`/`CONCISE_TYPE` write.
    ///
    /// Types outside the table keep their current values, as in msodbcsql;
    /// the bind paths zero the record first (`SetADRec`/`SetADRecBP`), see
    /// [`Self::reset_app_type_defaults`].
    ///
    /// msodbcsql stores `SQL_DESC_LENGTH` and `SQL_DESC_PRECISION` in one
    /// union (`cbPrecision`/`cbColDef`) and reports the scale as the
    /// precision for its datetime and interval types (`GetDescField`,
    /// `sqlcdesc.cpp:2298`). This record keeps the three separately, so the
    /// table writes the values those getters return. Measured on Driver
    /// 18.6.2.1 (`SQL_DRIVER_VER` 18.06.0002) on Windows.
    pub(crate) fn apply_app_type_defaults(&mut self, c_type: SqlSmallInt) {
        use crate::api::odbc_types::{
            SQL_C_BINARY, SQL_C_CHAR, SQL_C_FLOAT, SQL_C_GUID, SQL_C_INTERVAL_DAY_TO_SECOND,
            SQL_C_INTERVAL_HOUR_TO_SECOND, SQL_C_INTERVAL_MINUTE_TO_SECOND, SQL_C_INTERVAL_SECOND,
            SQL_C_INTERVAL_YEAR, SQL_C_NUMERIC, SQL_C_SS_TIME2, SQL_C_SS_TIMESTAMPOFFSET,
            SQL_C_TYPE_DATE, SQL_C_TYPE_TIME, SQL_C_TYPE_TIMESTAMP, SQL_PREC_NUMERIC,
        };

        let (length, precision, scale): (SqlULen, SqlSmallInt, SqlSmallInt) =
            match crate::api::type_rules::canonical_c_type(c_type) {
                SQL_C_CHAR | SQL_C_BINARY => (1, 1, self.scale),
                SQL_C_GUID => (16, 16, self.scale),
                SQL_C_NUMERIC => (38, SQL_PREC_NUMERIC, 0),
                SQL_C_FLOAT => (24, 24, self.scale),
                SQL_C_TYPE_DATE => (self.length, 0, 0),
                SQL_C_TYPE_TIME
                | SQL_C_TYPE_TIMESTAMP
                | SQL_C_SS_TIME2
                | SQL_C_SS_TIMESTAMPOFFSET => (self.length, 7, 7),
                SQL_C_INTERVAL_SECOND
                | SQL_C_INTERVAL_DAY_TO_SECOND
                | SQL_C_INTERVAL_HOUR_TO_SECOND
                | SQL_C_INTERVAL_MINUTE_TO_SECOND => (2, 6, 6),
                SQL_C_INTERVAL_YEAR..=SQL_C_INTERVAL_MINUTE_TO_SECOND => (2, 0, 0),
                _ => return,
            };
        self.length = length;
        self.precision = precision;
        self.scale = scale;
    }

    /// The bind-time form of [`Self::apply_app_type_defaults`]: msodbcsql's
    /// `SetADRec`/`SetADRecBP` zero the record before applying the defaults
    /// (`sqlcdesc.cpp:2615`, `:2883`), so no earlier binding's length,
    /// precision, scale or vector dimension survives a rebind.
    pub(crate) fn reset_app_type_defaults(&mut self, c_type: SqlSmallInt) {
        self.length = 0;
        self.precision = 0;
        self.scale = 0;
        self.vector_dimension = 0;
        self.apply_app_type_defaults(c_type);
    }

    /// msodbcsql keeps one size for an IPD vector record, read and written
    /// through `SQL_DESC_LENGTH`, `SQL_DESC_OCTET_LENGTH` and (truncated to a
    /// SWORD) `SQL_DESC_PRECISION`.
    pub(crate) fn set_ipd_vector_size(&mut self, size: SqlULen) {
        self.length = size;
        self.octet_length = size as SqlLen;
        self.precision = size as SqlSmallInt;
    }

    /// `SQL_DESC_TYPE`, the verbose form of `concise_type`: `SQL_TYPE_TIME`/
    /// `SQL_TYPE_TIMESTAMP` collapse to `SQL_DATETIME`, with the member
    /// identified by `datetime_interval_code`; every other type — including
    /// `SQL_TYPE_DATE` — reports its concise value unchanged.
    ///
    /// `SQL_TYPE_DATE` is deliberately excluded from the fold, not an
    /// oversight: verified against msodbcsql's own `GetDescField`
    /// (`sqlcdesc.cpp:2226-2236`), which special-cases its stored `SQL_DATE`
    /// tag to answer `SQL_DESC_TYPE = SQL_TYPE_DATE` — *not* the verbose
    /// `SQL_DATETIME` its `SQL_TIME`/`SQL_TIMESTAMP` siblings fold to — and
    /// matches this crate's own `SQLColAttributeW` (`col_attribute.rs`'s
    /// `verbose_type`, `is_odbc_timestamp` excludes `TdsDataType::DateN` for
    /// the identical reason), which an IRD populated from live column
    /// metadata must agree with (AB#47437's consistency requirement) —
    /// folding `SQL_TYPE_DATE` here would silently disagree with that
    /// already-verified answer for every `date` column.
    ///
    /// Otherwise deliberately simpler than msodbcsql's equivalent:
    /// msodbcsql stores descriptor types in a 2.x-era internal
    /// representation and remaps on both read and write. This driver
    /// targets ODBC 3.x only
    /// (`.github/instructions/mssql-odbc.instructions.md`) and stores the
    /// 3.x concise value directly, so verbose synthesis is a direct type
    /// check rather than a remap. The ODBC `SQL_INTERVAL_*` family is
    /// likewise not folded to a verbose `SQL_INTERVAL`: SQL Server has no
    /// interval SQL type, so no concise interval value can ever reach a
    /// descriptor record through this driver's execution path.
    pub(crate) fn verbose_type(&self) -> SqlSmallInt {
        use crate::api::odbc_types::{SQL_DATETIME, SQL_TYPE_TIME, SQL_TYPE_TIMESTAMP};
        match self.concise_type {
            SQL_TYPE_TIME | SQL_TYPE_TIMESTAMP => SQL_DATETIME,
            _ => self.concise_type,
        }
    }
}

#[derive(Debug)]
pub(crate) struct DescState {
    pub(crate) diag_records: DiagRecords,
    pub(crate) header: DescHeader,
    /// 1-based descriptor records: `records[0]` is record number 1.
    pub(crate) records: Vec<DescRecord>,
    /// IRD only: the current result set's `SQL_CA_SS_DATA_CLASSIFICATION`
    /// payload. Replaced with the records, so a result set never reports an
    /// earlier one's classification, as msodbcsql's `ReleaseColinfo` clears
    /// it with the column metadata.
    pub(crate) data_classification: Option<DataClassification>,
}

/// One result set's `SQL_CA_SS_DATA_CLASSIFICATION` payload. The id is unique
/// per result set, so a connection sweep can tell the classification it kept
/// from one a later execute of the same statement put there.
#[derive(Debug)]
pub(crate) struct DataClassification {
    pub(crate) id: u64,
    pub(crate) payload: Box<[u8]>,
}

impl DataClassification {
    pub(crate) fn new(payload: Box<[u8]>) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self {
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            payload,
        }
    }
}

impl DescState {
    /// Returns the record at 1-based `record_number`, or `None` if it does
    /// not exist (`record_number < 1` or `> SQL_DESC_COUNT`).
    pub(crate) fn record(&self, record_number: SqlSmallInt) -> Option<&DescRecord> {
        let index = usize::try_from(record_number).ok()?.checked_sub(1)?;
        self.records.get(index)
    }

    /// Mutable counterpart of [`Self::record`].
    pub(crate) fn record_mut(&mut self, record_number: SqlSmallInt) -> Option<&mut DescRecord> {
        let index = usize::try_from(record_number).ok()?.checked_sub(1)?;
        self.records.get_mut(index)
    }

    /// Grows or shrinks the record list to `count`, per `SQL_DESC_COUNT`
    /// write semantics: shrinking discards trailing records; growing
    /// default-initializes only the newly exposed ones. Mirrors msodbcsql's
    /// `AllocPlex`/`FreePlex` (`sqlcdesc.cpp:3752-3901` for AD,
    /// `4318-4463` for IPD): existing records are preserved, not
    /// reinitialized, on either grow or shrink.
    pub(crate) fn set_record_count(&mut self, count: usize, kind: DescKind) {
        if count < self.records.len() {
            self.records.truncate(count);
        } else {
            self.records
                .resize_with(count, || DescRecord::default_for(kind));
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TvpColumnOverrides {
    pub(crate) app_length: Option<SqlULen>,
    pub(crate) ipd_octet_length: Option<SqlLen>,
    pub(crate) ipd_name: Option<Arc<String>>,
    pub(crate) ipd_vector_dimension: Option<u16>,
    pub(crate) app_vector_dimension: Option<u16>,
}

impl DescHandle {
    /// Drops the UDT identities `SQLDescribeParam` auto-filled, keeping any the
    /// application set through `SQLSetDescField`. Call when new SQL supersedes
    /// the text a name was described from - the identity belongs to that text,
    /// not to the binding, and a record the application later binds would
    /// otherwise carry it onto an unrelated statement.
    ///
    /// Only the three wire-relevant parts are dropped; an assembly-qualified
    /// name the application set is echo-only state that no describe *in this
    /// driver* supplies (`read_udt_names` deliberately skips the column), so
    /// it outlives the identity it was written beside.
    ///
    /// Never call with a STMT lock held (see the crate's locking rules).
    /// Returns `SQL_ERROR` on a poisoned mutex rather than reporting success
    /// with a stale identity still in place.
    pub(crate) fn clear_auto_filled_udt_names(&self) -> SqlReturn {
        let Ok(mut state) = self.inner.lock() else {
            error!("clearing auto-filled UDT names: desc mutex poisoned");
            return SQL_ERROR;
        };
        for record in &mut state.records {
            if record.udt_name_claimed == UdtNameClaims::default()
                && record.udt_names.as_ref().is_none_or(|names| {
                    names.type_name.is_empty()
                        && names.tvp_type_name.is_empty()
                        && names.assembly_type_name.is_empty()
                })
            {
                continue;
            }
            let Some(names) = record.udt_names.as_mut().map(Arc::make_mut) else {
                continue;
            };
            // Per part: an application's write survives, an auto-filled one
            // goes. Clearing a part rather than the record keeps the rest -
            // including the echo-only assembly name, which no describe can
            // restore - and leaves the cleared parts refreshable, since
            // `refine_ipd` treats an unclaimed part as the server's to supply.
            if !record.udt_name_claimed.catalog {
                names.catalog.clear();
            }
            if !record.udt_name_claimed.schema {
                names.schema.clear();
            }
            if !record.udt_name_claimed.type_name {
                names.type_name.clear();
            }
            if !record.udt_name_claimed.tvp_type_name {
                names.tvp_type_name.clear();
            }
            // Nothing left worth keeping: no claimed part, no assembly name.
            if record.udt_name_claimed.none()
                && names.assembly_type_name.is_empty()
                && names.tvp_type_name.is_empty()
            {
                record.udt_names = None;
            }
        }
        SQL_SUCCESS
    }

    /// Captures partial failed writes too. Never acquires DBC/STMT while DESC
    /// is locked: the ARD fetch and APD execute checks both run before the
    /// DESC lock is taken.
    pub(crate) fn update_definition(
        &self,
        record_number: SqlSmallInt,
        op: &str,
        update: impl FnOnce(&mut DescState) -> SqlReturn,
    ) -> SqlReturn {
        // The ARD half is the fetch gate; the APD half is the parameter-side
        // equivalent (AB#48943) — nothing else refuses a descriptor-spelling
        // write while the owning statement is mid-execute, while the statement
        // spelling does, so without it the two spellings of one value disagree
        // exactly where the value bounds an application buffer.
        self.update_definition_gated(
            record_number,
            op,
            matches!(self.kind, DescKind::AppRow | DescKind::Ad),
            matches!(self.kind, DescKind::AppParam | DescKind::Ad),
            update,
        )
    }

    /// [`Self::update_definition`] with the reader gate chosen by the caller.
    /// Used for the IRD/IPD status and rows-processed pointers, so that their
    /// descriptor spelling is refused mid-fetch/execute like the attribute
    /// spelling. Only those two fields: other IRD writes must keep `HY016`.
    pub(crate) fn update_definition_gated(
        &self,
        record_number: SqlSmallInt,
        op: &str,
        want_fetch: bool,
        want_exec: bool,
        update: impl FnOnce(&mut DescState) -> SqlReturn,
    ) -> SqlReturn {
        let readers = self.readers_through(want_fetch, want_exec);
        let Ok(mut state) = self.inner.lock() else {
            error!("{op}: desc mutex poisoned");
            return SQL_ERROR;
        };
        free_errors(&mut state);
        let (fetching, executing) = match readers {
            Ok(pair) => pair,
            Err(()) => {
                post_sql_error(
                    &mut state,
                    SQLSTATE_HY000,
                    0,
                    "Internal error checking descriptor statement state",
                );
                return SQL_ERROR;
            }
        };
        if fetching {
            error!("{op}: a fetch is in progress through this descriptor");
            post_diag(&mut state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        }
        if executing {
            error!("{op}: an execute is in progress through this descriptor");
            post_diag(&mut state, ERR_FUNCTION_SEQUENCE);
            return SQL_ERROR;
        }
        let is_ipd = self.kind == DescKind::ImpParam;
        let previous_count = state.records.len();
        let previous = is_ipd
            .then(|| {
                state
                    .record(record_number)
                    .map(DescRecord::parameter_definition)
            })
            .flatten();
        let rc = update(&mut state);
        let first_changed = if !is_ipd {
            None
        } else if previous_count != state.records.len() {
            Some(previous_count.min(state.records.len()) + 1)
        } else if previous
            != state
                .record(record_number)
                .map(DescRecord::parameter_definition)
        {
            usize::try_from(record_number).ok()
        } else {
            None
        };
        drop(state);
        if let Some(first_changed) = first_changed
            && self.invalidate_prepared_owner(first_changed).is_err()
        {
            error!("{op}: failed invalidating prepared parameter definition");
            if let Ok(mut state) = self.inner.lock() {
                post_sql_error(
                    &mut state,
                    SQLSTATE_HY000,
                    0,
                    "Internal error invalidating prepared parameter definition",
                );
            }
            return SQL_ERROR;
        }
        rc
    }

    /// One DBC -> STMT walk answering both reader questions.
    ///
    /// `want_fetch` asks whether any statement is fetching through this
    /// descriptor as its effective ARD; the fetch writes through pointers it
    /// snapshotted from these records. `want_exec` asks the same of execution
    /// through it as an effective APD, which snapshots the parameter-set size
    /// and then walks the application's operation and status arrays to that
    /// count. An explicit descriptor may be the ARD or APD of several
    /// statements at once, so every statement on the connection is checked, in
    /// DBC -> STMT order — a statement's own `FETCH_IN_PROGRESS`/`EXEC_STARTED`
    /// says nothing about its siblings. (`SQLBindCol` and
    /// `SQLFreeStmt(SQL_UNBIND)` check only their own statement, so a shared
    /// explicit ARD stays mutable through a sibling while another fetches.)
    ///
    /// Both answers come from one pass: `update_definition` needs both for a
    /// `DescKind::Ad`, and it wraps *every* descriptor write, so asking
    /// separately would make binding N columns cost 2N connection-wide walks.
    /// `set_stmt_attr::set_desc_header` also calls this directly, with
    /// narrower predicates, so its diagnostic lands on the statement the
    /// application called.
    pub(crate) fn readers_through(
        &self,
        want_fetch: bool,
        want_exec: bool,
    ) -> Result<(bool, bool), ()> {
        if !want_fetch && !want_exec {
            return Ok((false, false));
        }
        let dbc = unsafe { handle_from_raw::<DbcHandle>(self.parent_dbc) };
        let Ok(dbc_state) = dbc.inner.lock() else {
            error!("checking descriptor reader state: dbc mutex poisoned");
            return Err(());
        };
        self.readers_through_locked(&dbc_state, want_fetch, want_exec)
    }

    pub(crate) fn readers_through_locked(
        &self,
        dbc_state: &DbcState,
        want_fetch: bool,
        want_exec: bool,
    ) -> Result<(bool, bool), ()> {
        if !want_fetch && !want_exec {
            return Ok((false, false));
        }
        // An *implicit* descriptor has exactly one possible reader: the
        // statement it belongs to. `SQL_ATTR_APP_ROW_DESC` /
        // `SQL_ATTR_APP_PARAM_DESC` reject another statement's implicit
        // descriptor with `HY017`, so `effective_ard`/`effective_apd` can point
        // here for at most one statement, and an IRD/IPD is never shared.
        // Finding it therefore ends the walk whether or not it is reading,
        // sparing the common case the full O(statements) traversal.
        let single_owner = !matches!(self.kind, DescKind::Ad);
        let (mut fetching, mut executing, mut owner_found) = (false, false, false);
        for &raw in &dbc_state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let Ok(state) = stmt.inner.lock() else {
                error!("checking descriptor reader state: stmt mutex poisoned");
                return Err(());
            };
            // A fetch also reads the IRD header, an execute the IPD header.
            if want_fetch
                && !fetching
                && (std::ptr::eq(state.effective_ard(stmt).cast::<DescHandle>(), self)
                    || std::ptr::eq(stmt.ird.cast::<DescHandle>(), self))
            {
                owner_found = true;
                fetching = state.has_state(STMT_STATE_FETCH_IN_PROGRESS);
            }
            if want_exec
                && !executing
                && (std::ptr::eq(state.effective_apd(stmt).cast::<DescHandle>(), self)
                    || std::ptr::eq(stmt.ipd.cast::<DescHandle>(), self))
            {
                owner_found = true;
                executing = state.has_state(STMT_STATE_EXEC_STARTED);
            }
            if (!want_fetch || fetching) && (!want_exec || executing) {
                break;
            }
            if single_owner && owner_found {
                break;
            }
        }
        Ok((fetching, executing))
    }

    pub(crate) fn update_focused_tvp_bindings(
        &self,
        record_number: SqlSmallInt,
        initial_binding: Option<crate::params::BoundParam>,
        focused_lengths: Option<TvpColumnOverrides>,
        is_valid: impl Fn(&crate::params::BoundParam) -> bool,
        update: impl FnMut(&mut crate::params::BoundParam),
    ) -> Result<Option<bool>, ()> {
        self.update_focused_tvp_bindings_after_validation(
            record_number,
            initial_binding,
            focused_lengths,
            is_valid,
            update,
            || {},
        )
    }

    fn update_focused_tvp_bindings_after_validation(
        &self,
        record_number: SqlSmallInt,
        initial_binding: Option<crate::params::BoundParam>,
        focused_lengths: Option<TvpColumnOverrides>,
        is_valid: impl Fn(&crate::params::BoundParam) -> bool,
        mut update: impl FnMut(&mut crate::params::BoundParam),
        after_validation: impl FnOnce(),
    ) -> Result<Option<bool>, ()> {
        let Some(column_index) = usize::try_from(record_number)
            .ok()
            .and_then(|number| number.checked_sub(1))
        else {
            return Ok(None);
        };
        let dbc = unsafe { handle_from_raw::<DbcHandle>(self.parent_dbc) };
        let Ok(dbc_state) = dbc.inner.lock() else {
            error!("updating focused TVP descriptor records: dbc mutex poisoned");
            return Err(());
        };

        let mut found = false;
        for &raw in &dbc_state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let Ok(mut state) = stmt.inner.lock() else {
                error!("validating focused TVP descriptor records: stmt mutex poisoned");
                return Err(());
            };
            let owns_focus = if self.kind == DescKind::ImpParam {
                std::ptr::eq(stmt.ipd.cast::<DescHandle>(), self)
            } else {
                std::ptr::eq(state.effective_apd(stmt).cast::<DescHandle>(), self)
            };
            if !owns_focus {
                continue;
            }
            let focus = state
                .vendor_attrs
                .get(crate::api::odbc_types::SQL_SOPT_SS_PARAM_FOCUS)
                .unwrap_or(0);
            if focus == 0 {
                continue;
            }
            let binding = state
                .tvp_column_bindings
                .get(&focus)
                .and_then(|columns| columns.get(column_index))
                .and_then(Option::as_ref)
                .or(initial_binding.as_ref());
            if let Some(binding) = binding {
                found = true;
                if !is_valid(binding) {
                    return Ok(Some(false));
                }
                if focused_lengths.is_some() {
                    let lengths = state.tvp_column_overrides.entry(focus).or_default();
                    if lengths.len() <= column_index {
                        let additional = column_index + 1 - lengths.len();
                        lengths.try_reserve_exact(additional).map_err(|_| {
                            error!("updating focused TVP descriptor lengths: allocation failed");
                        })?;
                        lengths.resize(column_index + 1, None);
                    }
                }
            }
        }
        if !found {
            return Ok(None);
        }

        after_validation();

        let mut updated = false;
        for &raw in &dbc_state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let Ok(mut state) = stmt.inner.lock() else {
                error!("updating focused TVP descriptor records: stmt mutex poisoned");
                return Err(());
            };
            let owns_focus = if self.kind == DescKind::ImpParam {
                std::ptr::eq(stmt.ipd.cast::<DescHandle>(), self)
            } else {
                std::ptr::eq(state.effective_apd(stmt).cast::<DescHandle>(), self)
            };
            if !owns_focus {
                continue;
            }
            let focus = state
                .vendor_attrs
                .get(crate::api::odbc_types::SQL_SOPT_SS_PARAM_FOCUS)
                .unwrap_or(0);
            if focus == 0 {
                continue;
            }
            let existing = state
                .tvp_column_bindings
                .get(&focus)
                .and_then(|columns| columns.get(column_index))
                .and_then(Option::as_ref)
                .is_some();
            let binding_updated = if existing {
                let Some(Some(binding)) = state
                    .tvp_column_bindings
                    .get_mut(&focus)
                    .and_then(|columns| columns.get_mut(column_index))
                else {
                    continue;
                };
                if !is_valid(binding) {
                    return Ok(Some(false));
                }
                update(binding);
                true
            } else if let Some(mut binding) = initial_binding {
                if !is_valid(&binding) {
                    return Ok(Some(false));
                }
                update(&mut binding);
                let columns = state.tvp_column_bindings.entry(focus).or_default();
                if columns.len() <= column_index {
                    let additional = column_index + 1 - columns.len();
                    columns.try_reserve(additional).map_err(|_| {
                        error!("updating focused TVP descriptor records: allocation failed");
                    })?;
                    columns.resize(column_index + 1, None);
                }
                columns[column_index] = Some(binding);
                true
            } else {
                false
            };
            if binding_updated {
                if let Some(lengths) = focused_lengths.as_ref() {
                    let Some(slot) = state
                        .tvp_column_overrides
                        .get_mut(&focus)
                        .and_then(|lengths| lengths.get_mut(column_index))
                    else {
                        error!("updating focused TVP descriptor lengths: reserved slot is missing");
                        return Err(());
                    };
                    let target = slot.get_or_insert_default();
                    if let Some(length) = lengths.app_length {
                        target.app_length = Some(length);
                    }
                    if let Some(length) = lengths.ipd_octet_length {
                        target.ipd_octet_length = Some(length);
                    }
                    if let Some(name) = lengths.ipd_name.as_ref() {
                        target.ipd_name = Some(Arc::clone(name));
                    }
                    if let Some(dimension) = lengths.ipd_vector_dimension {
                        target.ipd_vector_dimension = Some(dimension);
                    }
                    if let Some(dimension) = lengths.app_vector_dimension {
                        target.app_vector_dimension = Some(dimension);
                    }
                }
                updated = true;
            }
        }
        Ok(updated.then_some(true))
    }

    pub(crate) fn focused_tvp_record_snapshot(
        &self,
        record_number: SqlSmallInt,
    ) -> Result<Option<(usize, DescRecord)>, ()> {
        let Some(column_index) = usize::try_from(record_number)
            .ok()
            .and_then(|number| number.checked_sub(1))
        else {
            return Ok(None);
        };
        let dbc = unsafe { handle_from_raw::<DbcHandle>(self.parent_dbc) };
        let Ok(dbc_state) = dbc.inner.lock() else {
            error!("reading focused TVP descriptor record: dbc mutex poisoned");
            return Err(());
        };
        let mut snapshot = None;
        for &raw in &dbc_state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let Ok(state) = stmt.inner.lock() else {
                error!("reading focused TVP descriptor record: stmt mutex poisoned");
                return Err(());
            };
            let owns_focus = if self.kind == DescKind::ImpParam {
                std::ptr::eq(stmt.ipd.cast::<DescHandle>(), self)
            } else {
                std::ptr::eq(state.effective_apd(stmt).cast::<DescHandle>(), self)
            };
            if !owns_focus {
                continue;
            }
            let focus = state
                .vendor_attrs
                .get(crate::api::odbc_types::SQL_SOPT_SS_PARAM_FOCUS)
                .unwrap_or(0);
            if focus == 0 {
                continue;
            }
            let columns = state.tvp_column_bindings.get(&focus);
            let count = columns.map_or(0, Vec::len);
            let binding = columns
                .and_then(|columns| columns.get(column_index))
                .copied()
                .flatten();
            let mut app_record = DescRecord::default_for(self.kind);
            let mut ipd_record = DescRecord::default_for(DescKind::ImpParam);
            if let Some(binding) = binding {
                binding.write_to_records(&mut app_record, &mut ipd_record);
                app_record.precision = binding.app_precision;
                app_record.scale = binding.app_scale;
            }
            let mut record = if self.kind == DescKind::ImpParam {
                ipd_record
            } else {
                app_record
            };
            let lengths = state
                .tvp_column_overrides
                .get(&focus)
                .and_then(|lengths| lengths.get(column_index))
                .cloned()
                .flatten();
            if let Some(lengths) = lengths {
                if self.kind == DescKind::ImpParam {
                    // A vector record's octet length aliases its column size.
                    if let Some(length) = lengths.ipd_octet_length
                        && record.concise_type != crate::api::odbc_types::SQL_SS_VECTOR
                    {
                        record.octet_length = length;
                    }
                    if let Some(name) = lengths.ipd_name {
                        record.name = name.as_ref().clone();
                    }
                    if let Some(dimension) = lengths.ipd_vector_dimension {
                        record.vector_dimension = dimension;
                    }
                } else {
                    if let Some(length) = lengths.app_length {
                        record.length = length;
                    }
                    if let Some(dimension) = lengths.app_vector_dimension {
                        record.vector_dimension = dimension;
                    }
                }
            }
            let current = (count, record);
            if snapshot
                .as_ref()
                .is_some_and(|snapshot| *snapshot != current)
            {
                error!(
                    "reading focused TVP descriptor record: associated statements have conflicting projections"
                );
                return Err(());
            }
            snapshot = Some(current);
        }
        Ok(snapshot)
    }

    pub(crate) fn focused_tvp_layout_header(&self) -> Result<Option<DescHeader>, ()> {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(self.parent_dbc) };
        let Ok(dbc_state) = dbc.inner.lock() else {
            error!("reading focused TVP descriptor headers: dbc mutex poisoned");
            return Err(());
        };
        let mut header = None;
        for &raw in &dbc_state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let Ok(state) = stmt.inner.lock() else {
                error!("reading focused TVP descriptor headers: stmt mutex poisoned");
                return Err(());
            };
            if !std::ptr::eq(state.effective_apd(stmt).cast::<DescHandle>(), self) {
                continue;
            }
            let focus = state
                .vendor_attrs
                .get(crate::api::odbc_types::SQL_SOPT_SS_PARAM_FOCUS)
                .unwrap_or(0);
            if focus != 0 {
                let focused_header = state
                    .tvp_column_layouts
                    .get(&focus)
                    .copied()
                    .unwrap_or_default();
                if header.is_some_and(|header| header != focused_header) {
                    error!(
                        "reading focused TVP descriptor headers: associated statements have conflicting layouts"
                    );
                    return Err(());
                }
                header = Some(focused_header);
            }
        }
        Ok(header)
    }

    pub(crate) fn focused_tvp_record_count(&self) -> Result<Option<usize>, ()> {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(self.parent_dbc) };
        let Ok(dbc_state) = dbc.inner.lock() else {
            error!("reading focused TVP descriptor count: dbc mutex poisoned");
            return Err(());
        };
        let mut count = None;
        for &raw in &dbc_state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let Ok(state) = stmt.inner.lock() else {
                error!("reading focused TVP descriptor count: stmt mutex poisoned");
                return Err(());
            };
            let owns_focus = if self.kind == DescKind::ImpParam {
                std::ptr::eq(stmt.ipd.cast::<DescHandle>(), self)
            } else {
                std::ptr::eq(state.effective_apd(stmt).cast::<DescHandle>(), self)
            };
            if !owns_focus {
                continue;
            }
            let focus = state
                .vendor_attrs
                .get(crate::api::odbc_types::SQL_SOPT_SS_PARAM_FOCUS)
                .unwrap_or(0);
            if focus != 0 {
                let focused_count = state.tvp_column_bindings.get(&focus).map_or(0, Vec::len);
                if count.is_some_and(|count| count != focused_count) {
                    error!(
                        "reading focused TVP descriptor count: associated statements have conflicting projections"
                    );
                    return Err(());
                }
                count = Some(focused_count);
            }
        }
        Ok(count)
    }

    pub(crate) fn update_focused_tvp_record_count(
        &self,
        record_count: usize,
    ) -> Result<Option<bool>, ()> {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(self.parent_dbc) };
        let Ok(dbc_state) = dbc.inner.lock() else {
            error!("updating focused TVP descriptor count: dbc mutex poisoned");
            return Err(());
        };
        let mut found = false;
        for &raw in &dbc_state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let Ok(mut state) = stmt.inner.lock() else {
                error!("reserving focused TVP descriptor records: stmt mutex poisoned");
                return Err(());
            };
            let owns_focus = if self.kind == DescKind::ImpParam {
                std::ptr::eq(stmt.ipd.cast::<DescHandle>(), self)
            } else {
                std::ptr::eq(state.effective_apd(stmt).cast::<DescHandle>(), self)
            };
            if !owns_focus {
                continue;
            }
            let focus = state
                .vendor_attrs
                .get(crate::api::odbc_types::SQL_SOPT_SS_PARAM_FOCUS)
                .unwrap_or(0);
            if focus == 0 {
                continue;
            }
            found = true;
            let columns = state.tvp_column_bindings.entry(focus).or_default();
            if columns.len() < record_count {
                columns
                    .try_reserve_exact(record_count - columns.len())
                    .map_err(|_| {
                        error!("updating focused TVP descriptor records: allocation failed");
                    })?;
            }
            if let Some(lengths) = state.tvp_column_overrides.get_mut(&focus)
                && lengths.len() < record_count
            {
                lengths
                    .try_reserve_exact(record_count - lengths.len())
                    .map_err(|_| {
                        error!("updating focused TVP descriptor lengths: allocation failed");
                    })?;
            }
        }
        if !found {
            return Ok(None);
        }

        for &raw in &dbc_state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let Ok(mut state) = stmt.inner.lock() else {
                error!("updating focused TVP descriptor records: stmt mutex poisoned");
                return Err(());
            };
            let owns_focus = if self.kind == DescKind::ImpParam {
                std::ptr::eq(stmt.ipd.cast::<DescHandle>(), self)
            } else {
                std::ptr::eq(state.effective_apd(stmt).cast::<DescHandle>(), self)
            };
            if !owns_focus {
                continue;
            }
            let focus = state
                .vendor_attrs
                .get(crate::api::odbc_types::SQL_SOPT_SS_PARAM_FOCUS)
                .unwrap_or(0);
            if focus != 0 {
                state
                    .tvp_column_bindings
                    .entry(focus)
                    .or_default()
                    .resize(record_count, None);
                if let Some(lengths) = state.tvp_column_overrides.get_mut(&focus) {
                    lengths.resize(record_count, None);
                }
            }
        }
        Ok(Some(true))
    }

    pub(crate) fn update_focused_tvp_layout_headers(
        &self,
        mut update: impl FnMut(&mut DescHeader),
    ) -> Result<Option<bool>, ()> {
        let dbc = unsafe { handle_from_raw::<DbcHandle>(self.parent_dbc) };
        let Ok(dbc_state) = dbc.inner.lock() else {
            error!("updating focused TVP descriptor headers: dbc mutex poisoned");
            return Err(());
        };
        let mut found = false;
        for &raw in &dbc_state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let Ok(mut state) = stmt.inner.lock() else {
                error!("updating focused TVP descriptor headers: stmt mutex poisoned");
                return Err(());
            };
            if !std::ptr::eq(state.effective_apd(stmt).cast::<DescHandle>(), self) {
                continue;
            }
            let focus = state
                .vendor_attrs
                .get(crate::api::odbc_types::SQL_SOPT_SS_PARAM_FOCUS)
                .unwrap_or(0);
            if focus == 0 {
                continue;
            }
            update(state.tvp_column_layouts.entry(focus).or_default());
            found = true;
        }
        Ok(found.then_some(true))
    }

    fn invalidate_prepared_owner(&self, first_changed: usize) -> Result<(), ()> {
        // The DM keeps the parent alive; its child list is protected for the
        // walk, matching SQLFreeHandle(DESC)'s existing DBC -> STMT traversal.
        let dbc = unsafe { handle_from_raw::<DbcHandle>(self.parent_dbc) };
        let Ok(state) = dbc.inner.lock() else {
            error!("invalidating IPD definition: dbc mutex poisoned");
            return Err(());
        };
        for &raw in &state.statements {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            if std::ptr::eq(stmt.ipd.cast::<DescHandle>(), self) {
                return stmt.invalidate_parameter_definition(first_changed);
            }
        }
        error!("invalidating IPD definition: owning statement not found");
        Err(())
    }

    pub(crate) fn new(kind: DescKind, alloc_type: SqlSmallInt, parent_dbc: *mut c_void) -> Self {
        Self {
            object_type: HandleType::Desc,
            kind,
            alloc_type,
            parent_dbc,
            inner: Mutex::new(DescState {
                diag_records: Default::default(),
                header: DescHeader {
                    alloc_type,
                    ..DescHeader::default()
                },
                records: Vec::new(),
                data_classification: None,
            }),
        }
    }

    /// `true` for an explicitly-allocated descriptor
    /// (`SQLAllocHandle(SQL_HANDLE_DESC, ...)`), `false` for one of the four
    /// implicit descriptors a statement owns from creation.
    pub(crate) fn is_explicit(&self) -> bool {
        self.alloc_type == SQL_DESC_ALLOC_USER
    }
}

impl HasObjectType for DescHandle {
    fn object_type_mut(&mut self) -> &mut HandleType {
        &mut self.object_type
    }
}

impl HasDiagnostics for DescState {
    fn diag_records(&self) -> &[DiagRecord] {
        &self.diag_records
    }
    fn diag_records_mut(&mut self) -> &mut DiagRecords {
        &mut self.diag_records
    }
}

// SAFETY: `DescHeader`/`DescRecord` hold raw pointers
// (`array_status_ptr`, `bind_offset_ptr`, `rows_processed_ptr`, `data_ptr`,
// `indicator_ptr`, `octet_length_ptr`), and `DescHandle` itself holds
// `parent_dbc`, which together prevent auto-derivation of
// `Send`/`Sync` for `DescState` and therefore `DescHandle` (same pattern as
// `StmtHandle`/`BoundParam`, which store the analogous application buffer
// addresses). Every one of the `DescHeader`/`DescRecord` pointers is an
// opaque application-owned address: copied in by
// `SQLSetDescFieldW`/`SQLSetStmtAttrW`, copied out by
// `SQLGetDescFieldW`/`SQLGetStmtAttrW`, and never dereferenced by this
// module. `parent_dbc` is set once at construction and never mutated, and the
// parent DBC is guaranteed alive because the DM ensures every descriptor —
// implicit (freed with its owning statement) or explicit (freed by
// `SQLFreeHandle(SQL_HANDLE_DESC)`) — is freed before its connection. The
// Driver Manager may legitimately call ODBC entry points for the same handle
// from different threads (serialized by `inner`'s mutex), so the handle
// itself must be `Send + Sync`.
unsafe impl Send for DescHandle {}
unsafe impl Sync for DescHandle {}

/// Where a `SQL_DESC_*` field's value lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldScope {
    /// `RecordNumber` must be `0`; the value applies to the whole descriptor.
    Header,
    /// `RecordNumber` must be `>= 1`; the value applies to one record.
    Record,
}

/// A field's supported operations for one descriptor kind, as returned by
/// [`classify_field`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FieldAccess {
    pub(crate) scope: FieldScope,
    pub(crate) writable: bool,
}

/// Classifies a `SQL_DESC_*` field identifier for a specific descriptor kind.
///
/// Returns `None` when the field is either not a real descriptor field this
/// driver recognizes, or not valid for `kind` at all — both cases are
/// `HY091` ("Invalid descriptor field identifier") at the call site, per
/// ODBC: that SQLSTATE covers "not one of the defined values... or not
/// defined for the descriptor type". Mirrors msodbcsql's
/// `IsDescriptorHeaderField`/`IsDescriptorRecordField`
/// (`sqlcdesc.cpp:3395-3462`) plus its per-kind `GetXField`/`SetXField`
/// accept-lists, collapsed into one table so `SQLGetDescFieldW` and
/// `SQLSetDescFieldW` share one source of truth instead of duplicating the
/// field enumeration.
///
/// IRD reports every otherwise-readable field as not writable:
/// `SQLSetDescFieldW` rejects every IRD field except
/// `SQL_DESC_ROWS_PROCESSED_PTR`/`SQL_DESC_ARRAY_STATUS_PTR`
/// (`sqlcdesc.cpp:1399-1405`), which this function marks writable for every
/// kind including IRD, matching msodbcsql special-casing those two ahead of
/// the general IRD-is-read-only gate (`sqlcdesc.cpp:1537-1541`).
///
/// Deliberately out of scope (see module docs): catalog-style descriptive
/// fields (`SQL_DESC_LABEL`, `TABLE_NAME`, `TYPE_NAME`, `SEARCHABLE`, etc.)
/// always return `None` here and are reported `HY091`, not because they are
/// invalid ODBC fields, but because this driver answers them through
/// `SQLColAttributeW` today and folding them into descriptor storage is
/// deferred to AB#47437's IRD-population design. `SQL_DESC_CASE_SENSITIVE` is
/// the exception: the IRD answers it (AB#52302).
pub(crate) fn classify_field(kind: DescKind, field: SqlUSmallInt) -> Option<FieldAccess> {
    use FieldScope::{Header, Record};

    let is_ad = kind.is_application();
    let is_ird = matches!(kind, DescKind::ImpRow);
    let is_ipd = matches!(kind, DescKind::ImpParam);

    let (scope, writable) = match field {
        // ---- Header fields ----------------------------------------------
        SQL_DESC_ALLOC_TYPE => (Header, false),
        SQL_DESC_COUNT => (Header, !is_ird),
        SQL_DESC_ARRAY_SIZE if is_ad => (Header, true),
        SQL_DESC_ARRAY_STATUS_PTR => (Header, true),
        SQL_DESC_BIND_OFFSET_PTR if is_ad => (Header, true),
        SQL_DESC_BIND_TYPE if is_ad => (Header, true),
        SQL_DESC_ROWS_PROCESSED_PTR if is_ird || is_ipd => (Header, true),
        // msodbcsql's `IsDescriptorHeaderField` (`sqlcdesc.cpp:3395-3410`)
        // makes both header fields, answered only by `GetIRDHeaderField`.
        SQL_CA_SS_DATA_CLASSIFICATION | SQL_CA_SS_DATA_CLASSIFICATION_VERSION if is_ird => {
            (Header, false)
        }

        // ---- Record fields common to every kind -------------------------
        SQL_DESC_TYPE
        | SQL_DESC_CONCISE_TYPE
        | SQL_DESC_DATETIME_INTERVAL_CODE
        | SQL_DESC_LENGTH
        | SQL_DESC_OCTET_LENGTH
        | SQL_DESC_PRECISION
        | SQL_DESC_SCALE => (Record, !is_ird),

        // ---- Record fields specific to application descriptors ----------
        SQL_DESC_DATA_PTR | SQL_DESC_INDICATOR_PTR | SQL_DESC_OCTET_LENGTH_PTR if is_ad => {
            (Record, true)
        }

        // ---- Record fields specific to implementation descriptors -------
        SQL_DESC_NULLABLE if is_ird || is_ipd => (Record, false),
        SQL_DESC_NAME if is_ird || is_ipd => (Record, is_ipd),
        // SQL_DESC_UNNAMED is derived from `name` on read (see
        // `DescRecord::name`'s doc comment) rather than stored separately,
        // but it is writable on IPD: the ODBC reference and msodbcsql's
        // `SetIPDField` (`sqlcdesc.cpp:4873-4884`) both make `SQL_UNNAMED`
        // (and only that value) a valid write that clears the parameter
        // name — see `set_unnamed` in set_desc_field.rs. Read-only on IRD,
        // matching SQL_DESC_NAME's own IRD/IPD split above.
        SQL_DESC_UNNAMED if is_ird || is_ipd => (Record, is_ipd),
        SQL_DESC_PARAMETER_TYPE if is_ipd => (Record, true),
        // Readable on every kind, writable except on the IRD
        // (`sqlcdesc.cpp:4242`, `5114`, `6426`, `7409`, `7524`).
        crate::api::odbc_types::SQL_CA_SS_VECTOR_DIMENSION => (Record, !is_ird),
        // Answered from the result column, as `SQLColAttribute` answers it
        // (`GetIRDField`, `sqlcdesc.cpp:6418`). msodbcsql also answers it on
        // the IPD from the server's case capability (`sqlcdesc.cpp:7285`);
        // this driver does not yet.
        SQL_DESC_CASE_SENSITIVE if is_ird => (Record, false),
        // The server type identity. The UDT trio (1218-1220) is UDT-specific;
        // the un-prefixed trio (`SQL_CA_SS_CATALOG_NAME`/`SCHEMA_NAME`/
        // `TYPE_NAME`, 1225-1227) is what a TVP uses for its three-part table
        // type name. Both spellings share catalog/schema/type storage.
        SQL_CA_SS_UDT_CATALOG_NAME
        | SQL_CA_SS_UDT_SCHEMA_NAME
        | SQL_CA_SS_UDT_TYPE_NAME
        | SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME
        | SQL_CA_SS_CATALOG_NAME
        | SQL_CA_SS_SCHEMA_NAME
        | SQL_CA_SS_TYPE_NAME
            if is_ipd =>
        {
            (Record, true)
        }
        _ => return None,
    };
    Some(FieldAccess { scope, writable })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::odbc_types::{SQL_DATETIME, SQL_TYPE_DATE, SQL_TYPE_TIMESTAMP};

    const ALL_KINDS: [DescKind; 5] = [
        DescKind::AppRow,
        DescKind::AppParam,
        DescKind::ImpRow,
        DescKind::ImpParam,
        DescKind::Ad,
    ];

    #[test]
    fn app_type_defaults_treat_2x_datetime_spellings_like_3x() {
        use crate::api::odbc_types::{
            SQL_C_DATE, SQL_C_TIME, SQL_C_TIMESTAMP, SQL_C_TYPE_DATE, SQL_C_TYPE_TIME,
            SQL_C_TYPE_TIMESTAMP,
        };

        for (old, new) in [
            (SQL_C_DATE, SQL_C_TYPE_DATE),
            (SQL_C_TIME, SQL_C_TYPE_TIME),
            (SQL_C_TIMESTAMP, SQL_C_TYPE_TIMESTAMP),
        ] {
            let lps = |c_type| {
                let mut r = DescRecord::default_for(DescKind::AppParam);
                (r.length, r.precision, r.scale) = (10, 5, 3);
                r.apply_app_type_defaults(c_type);
                (r.length, r.precision, r.scale)
            };
            assert_eq!(lps(old), lps(new), "{old}");
        }
    }

    #[test]
    fn focused_tvp_update_revalidates_after_focus_changes() {
        use crate::api::odbc_types::{SQL_C_NUMERIC, SQL_NUMERIC, SQL_PARAM_INPUT};

        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
        let desc = unsafe { handle_from_raw::<DescHandle>(h.apd()) };
        {
            let mut state = stmt.inner.lock().unwrap();
            state.vendor_attrs.store_param_focus(1);
            let binding = |precision, scale| {
                Some(crate::params::BoundParam {
                    input_output_type: SQL_PARAM_INPUT,
                    c_type: SQL_C_NUMERIC,
                    sql_type: SQL_NUMERIC,
                    column_size: 10,
                    decimal_digits: scale,
                    app_datetime_interval_code: None,
                    sql_datetime_interval_code: None,
                    app_precision: precision,
                    app_scale: scale,
                    parameter_value_ptr: std::ptr::null_mut(),
                    buffer_length: 0,
                    strlen_or_ind_ptr: std::ptr::null_mut(),
                    octet_length_ptr: std::ptr::null_mut(),
                })
            };
            state.tvp_column_bindings.insert(1, vec![binding(10, 2)]);
            state.tvp_column_bindings.insert(2, vec![binding(10, 8)]);
        }

        let result = desc.update_focused_tvp_bindings_after_validation(
            1,
            None,
            None,
            |binding| binding.app_scale <= 5,
            |binding| binding.app_precision = 5,
            || {
                let mut state = stmt.inner.lock().unwrap();
                state.vendor_attrs.store_param_focus(2);
            },
        );

        assert!(matches!(result, Ok(Some(false))));
        let state = stmt.inner.lock().unwrap();
        let a = state.tvp_column_bindings[&1][0].unwrap();
        let b = state.tvp_column_bindings[&2][0].unwrap();
        assert_eq!((a.app_precision, a.app_scale), (10, 2));
        assert_eq!((b.app_precision, b.app_scale), (10, 8));
    }

    #[test]
    fn shared_apd_rejects_conflicting_focused_tvp_layouts() {
        let mut h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let second_stmt = h.alloc_extra_stmt();
        let shared_apd = h.alloc_explicit_desc();
        for (stmt_handle, focus, array_size) in [(h.stmt, 1, 1), (second_stmt, 2, 2)] {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(stmt_handle) };
            let mut state = stmt.inner.lock().unwrap();
            state.active_apd = Some(shared_apd);
            state.vendor_attrs.store_param_focus(focus);
            state.tvp_column_layouts.insert(
                focus,
                DescHeader {
                    array_size,
                    ..DescHeader::default()
                },
            );
        }

        let desc = unsafe { handle_from_raw::<DescHandle>(shared_apd) };
        assert!(desc.focused_tvp_layout_header().is_err());
    }

    #[test]
    fn shared_apd_ignores_focused_ipd_octet_length() {
        use crate::api::{SQLGetDescFieldW, SQLSetDescFieldW};

        let mut h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let second_stmt = h.alloc_extra_stmt();
        let shared_apd = h.alloc_explicit_desc();
        for raw in [h.stmt, second_stmt] {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            let mut state = stmt.inner.lock().unwrap();
            state.active_apd = Some(shared_apd);
            state.vendor_attrs.store_param_focus(1);
        }
        assert_eq!(
            unsafe {
                SQLSetDescFieldW(
                    shared_apd,
                    1,
                    SQL_DESC_OCTET_LENGTH as SqlSmallInt,
                    std::ptr::null_mut(),
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                SQLSetDescFieldW(
                    h.ipd(),
                    1,
                    SQL_DESC_OCTET_LENGTH as SqlSmallInt,
                    8isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        let mut length: SqlULen = SqlULen::MAX;
        assert_eq!(
            unsafe {
                SQLGetDescFieldW(
                    shared_apd,
                    1,
                    SQL_DESC_LENGTH as SqlSmallInt,
                    (&mut length as *mut SqlULen).cast(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(length, 0);
        assert_eq!(
            unsafe {
                SQLSetDescFieldW(
                    shared_apd,
                    1,
                    SQL_DESC_LENGTH as SqlSmallInt,
                    12isize as SqlPointer,
                    0,
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(
            unsafe {
                SQLGetDescFieldW(
                    shared_apd,
                    1,
                    SQL_DESC_LENGTH as SqlSmallInt,
                    (&mut length as *mut SqlULen).cast(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_SUCCESS
        );
        assert_eq!(length, 12);
    }

    #[test]
    fn shared_apd_reads_ignore_focused_ipd_scale_and_type() {
        use crate::api::odbc_types::{SQL_C_NUMERIC, SQL_NUMERIC, SQL_PARAM_OUTPUT, SQL_VARCHAR};
        use crate::api::{SQLGetDescFieldW, SQLGetDescRecW, SQLSetDescFieldW};

        let mut h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let second_stmt = h.alloc_extra_stmt();
        let shared_apd = h.alloc_explicit_desc();
        for raw in [h.stmt, second_stmt] {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            {
                let mut state = stmt.inner.lock().unwrap();
                state.active_apd = Some(shared_apd);
                state.vendor_attrs.store_param_focus(1);
            }
        }
        for (field, value) in [
            (SQL_DESC_CONCISE_TYPE, SQL_C_NUMERIC as isize),
            (SQL_DESC_PRECISION, 10),
            (SQL_DESC_SCALE, 2),
        ] {
            assert_eq!(
                unsafe {
                    SQLSetDescFieldW(shared_apd, 1, field as SqlSmallInt, value as SqlPointer, 0)
                },
                SQL_SUCCESS
            );
        }
        for raw in [h.stmt, second_stmt] {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(raw) };
            assert_eq!(
                unsafe {
                    SQLSetDescFieldW(
                        stmt.ipd,
                        1,
                        SQL_DESC_CONCISE_TYPE as SqlSmallInt,
                        SQL_NUMERIC as isize as SqlPointer,
                        0,
                    )
                },
                SQL_SUCCESS
            );
        }
        for (field, value) in [
            (SQL_DESC_PRECISION, 12isize),
            (SQL_DESC_SCALE, 3),
            (SQL_DESC_LENGTH, 20),
            (SQL_DESC_PARAMETER_TYPE, SQL_PARAM_OUTPUT as isize),
            (SQL_DESC_CONCISE_TYPE, SQL_VARCHAR as isize),
        ] {
            assert_eq!(
                unsafe {
                    SQLSetDescFieldW(h.ipd(), 1, field as SqlSmallInt, value as SqlPointer, 0)
                },
                SQL_SUCCESS
            );
            let mut scale: SqlSmallInt = -1;
            assert_eq!(
                unsafe {
                    SQLGetDescFieldW(
                        shared_apd,
                        1,
                        SQL_DESC_SCALE as SqlSmallInt,
                        (&mut scale as *mut SqlSmallInt).cast(),
                        0,
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS,
                "IPD field {field}"
            );
            assert_eq!(scale, 2);
            let mut precision = -1;
            assert_eq!(
                unsafe {
                    SQLGetDescRecW(
                        shared_apd,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &mut precision,
                        &mut scale,
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS,
                "IPD field {field}"
            );
            assert_eq!((precision, scale), (10, 2));
        }
        let stmt = unsafe { handle_from_raw::<StmtHandle>(second_stmt) };
        stmt.inner
            .lock()
            .unwrap()
            .tvp_column_bindings
            .get_mut(&1)
            .unwrap()[0]
            .as_mut()
            .unwrap()
            .app_scale = 1;
        let desc = unsafe { handle_from_raw::<DescHandle>(shared_apd) };
        assert!(desc.focused_tvp_record_snapshot(1).is_err());
        let mut scale: SqlSmallInt = -1;
        assert_eq!(
            unsafe {
                SQLGetDescFieldW(
                    shared_apd,
                    1,
                    SQL_DESC_SCALE as SqlSmallInt,
                    (&mut scale as *mut SqlSmallInt).cast(),
                    0,
                    std::ptr::null_mut(),
                )
            },
            SQL_ERROR
        );
        assert_eq!(scale, -1);
        assert_eq!(
            unsafe {
                SQLGetDescRecW(
                    shared_apd,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut scale,
                    std::ptr::null_mut(),
                )
            },
            SQL_ERROR
        );
        assert_eq!(scale, -1);
    }

    #[test]
    fn special_parameter_definitions_keep_size_precision_and_scale() {
        use crate::api::odbc_types::{SQL_SS_UDT, SQL_SS_VECTOR};

        for sql_type in [SQL_SS_VECTOR, SQL_SS_UDT] {
            let mut record = DescRecord::default_for(DescKind::ImpParam);
            record.concise_type = sql_type;
            for field in 0..3 {
                let previous = record.parameter_definition();
                match field {
                    0 => record.length += 4,
                    1 => record.precision += 1,
                    _ => record.scale += 1,
                }
                assert_ne!(record.parameter_definition(), previous);
            }
        }
    }

    #[test]
    fn alloc_type_is_read_only_header_field_everywhere() {
        for kind in ALL_KINDS {
            let access = classify_field(kind, SQL_DESC_ALLOC_TYPE).unwrap();
            assert_eq!(access.scope, FieldScope::Header);
            assert!(!access.writable, "{kind:?}");
        }
    }

    #[test]
    fn count_is_writable_everywhere_except_ird() {
        for kind in ALL_KINDS {
            let access = classify_field(kind, SQL_DESC_COUNT).unwrap();
            assert_eq!(access.scope, FieldScope::Header);
            assert_eq!(access.writable, kind != DescKind::ImpRow, "{kind:?}");
        }
    }

    #[test]
    fn array_size_and_bind_fields_are_ad_only() {
        for field in [
            SQL_DESC_ARRAY_SIZE,
            SQL_DESC_BIND_OFFSET_PTR,
            SQL_DESC_BIND_TYPE,
        ] {
            assert!(classify_field(DescKind::AppRow, field).is_some());
            assert!(classify_field(DescKind::AppParam, field).is_some());
            assert!(classify_field(DescKind::ImpRow, field).is_none());
            assert!(classify_field(DescKind::ImpParam, field).is_none());
        }
    }

    #[test]
    fn rows_processed_ptr_is_implementation_only() {
        assert!(classify_field(DescKind::AppRow, SQL_DESC_ROWS_PROCESSED_PTR).is_none());
        assert!(classify_field(DescKind::AppParam, SQL_DESC_ROWS_PROCESSED_PTR).is_none());
        assert!(classify_field(DescKind::ImpRow, SQL_DESC_ROWS_PROCESSED_PTR).is_some());
        assert!(classify_field(DescKind::ImpParam, SQL_DESC_ROWS_PROCESSED_PTR).is_some());
    }

    #[test]
    fn array_status_ptr_is_writable_on_every_kind_including_ird() {
        for kind in ALL_KINDS {
            let access = classify_field(kind, SQL_DESC_ARRAY_STATUS_PTR).unwrap();
            assert!(access.writable, "{kind:?}");
        }
    }

    #[test]
    fn common_record_fields_are_read_only_on_ird_only() {
        for field in [
            SQL_DESC_TYPE,
            SQL_DESC_CONCISE_TYPE,
            SQL_DESC_DATETIME_INTERVAL_CODE,
            SQL_DESC_LENGTH,
            SQL_DESC_OCTET_LENGTH,
            SQL_DESC_PRECISION,
            SQL_DESC_SCALE,
        ] {
            for kind in ALL_KINDS {
                let access = classify_field(kind, field).unwrap();
                assert_eq!(access.scope, FieldScope::Record);
                assert_eq!(
                    access.writable,
                    kind != DescKind::ImpRow,
                    "{kind:?} {field}"
                );
            }
        }
    }

    #[test]
    fn data_and_indicator_pointer_fields_are_ad_only() {
        for field in [
            SQL_DESC_DATA_PTR,
            SQL_DESC_INDICATOR_PTR,
            SQL_DESC_OCTET_LENGTH_PTR,
        ] {
            assert!(classify_field(DescKind::AppRow, field).unwrap().writable);
            assert!(classify_field(DescKind::AppParam, field).unwrap().writable);
            assert!(classify_field(DescKind::ImpRow, field).is_none());
            assert!(classify_field(DescKind::ImpParam, field).is_none());
        }
    }

    #[test]
    fn nullable_is_read_only_on_ird_and_ipd_only() {
        assert!(classify_field(DescKind::AppRow, SQL_DESC_NULLABLE).is_none());
        assert!(classify_field(DescKind::AppParam, SQL_DESC_NULLABLE).is_none());
        for kind in [DescKind::ImpRow, DescKind::ImpParam] {
            let access = classify_field(kind, SQL_DESC_NULLABLE).unwrap();
            assert!(!access.writable, "{kind:?}");
        }
    }

    #[test]
    fn case_sensitive_is_a_read_only_ird_record_field() {
        let access = classify_field(DescKind::ImpRow, SQL_DESC_CASE_SENSITIVE).unwrap();
        assert_eq!(access.scope, FieldScope::Record);
        assert!(!access.writable);
        for kind in [DescKind::AppRow, DescKind::AppParam, DescKind::ImpParam] {
            assert!(
                classify_field(kind, SQL_DESC_CASE_SENSITIVE).is_none(),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn name_is_writable_on_ipd_but_not_ird() {
        assert!(classify_field(DescKind::AppRow, SQL_DESC_NAME).is_none());
        assert!(classify_field(DescKind::AppParam, SQL_DESC_NAME).is_none());
        assert!(
            !classify_field(DescKind::ImpRow, SQL_DESC_NAME)
                .unwrap()
                .writable
        );
        assert!(
            classify_field(DescKind::ImpParam, SQL_DESC_NAME)
                .unwrap()
                .writable
        );
    }

    /// Regression: `SQL_DESC_UNNAMED` is derived from `name` on read
    /// (`DescRecord`'s doc comment) but is writable on IPD to `SQL_UNNAMED`
    /// — the ODBC reference and msodbcsql's `SetIPDField` both make this the
    /// one legal write for the field (see `set_unnamed` in
    /// set_desc_field.rs). Read-only on IRD and on the application
    /// descriptors, where the field isn't valid at all.
    #[test]
    fn unnamed_is_writable_only_on_ipd() {
        assert!(classify_field(DescKind::AppRow, SQL_DESC_UNNAMED).is_none());
        assert!(classify_field(DescKind::AppParam, SQL_DESC_UNNAMED).is_none());
        assert!(
            !classify_field(DescKind::ImpRow, SQL_DESC_UNNAMED)
                .unwrap()
                .writable
        );
        assert!(
            classify_field(DescKind::ImpParam, SQL_DESC_UNNAMED)
                .unwrap()
                .writable
        );
    }

    #[test]
    fn parameter_type_is_ipd_only() {
        assert!(classify_field(DescKind::AppRow, SQL_DESC_PARAMETER_TYPE).is_none());
        assert!(classify_field(DescKind::AppParam, SQL_DESC_PARAMETER_TYPE).is_none());
        assert!(classify_field(DescKind::ImpRow, SQL_DESC_PARAMETER_TYPE).is_none());
        assert!(
            classify_field(DescKind::ImpParam, SQL_DESC_PARAMETER_TYPE)
                .unwrap()
                .writable
        );
    }

    /// The UDT identity is supplied by the application on the IPD; no other
    /// descriptor kind takes a *write*. The IRD read route is closed too, and
    /// the `ImpRow` arm below is what holds it closed: `classify_field` is the
    /// sole gate on the read path, so `SQLGetDescField(IRD, SQL_CA_SS_UDT_*)`
    /// answers `HY091` (`get_desc_field.rs:140`) and the `SQL_CA_SS_UDT_*`
    /// arms below it are unreachable for that kind. `SQLColAttribute` is the
    /// way to a result column's UDT identity, answering all four parts out of
    /// `COLMETADATA`'s `UDT_INFO` (`col_attribute.rs:286-309`).
    ///
    /// GAP, not a deliberate deviation - msodbcsql *does* serve that route.
    /// `SQLGetDescFieldW`'s default arm dispatches `SQL_HANDLE_IRD` to
    /// `GetIRDField` with `fSQLGETDESCFIELD` (`sqlcdesc.cpp:2390`), which
    /// answers the UDT name parts from the column's name pool
    /// (`sqlcdesc.cpp:6844-6880`); no gate there separates that caller from
    /// `SQLColAttribute`. Source reading only - no comparison run measures it,
    /// and the `sqlcdesc.cpp:4891-4957` citation below covers the IPD *write*
    /// side, which is not evidence for the read side.
    ///
    /// The gap predates the UDT parameter work: these fields were absent from
    /// `classify_field` for every kind before it, so the IRD read was already
    /// refused. Wiring it up is result-column work. This assertion pins the
    /// current behavior, so opening the route is a deliberate edit rather than
    /// a silent one. NEEDS A WORK ITEM - see the reply on this PR's
    /// `parity-deviations.md` thread.
    ///
    /// All four parts are writable, matching msodbcsql
    /// (`sqlcdesc.cpp:4891-4957`), even though only the first three reach the
    /// wire.
    #[test]
    fn udt_name_fields_are_writable_on_ipd_only() {
        for field in [
            SQL_CA_SS_UDT_CATALOG_NAME,
            SQL_CA_SS_UDT_SCHEMA_NAME,
            SQL_CA_SS_UDT_TYPE_NAME,
            SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME,
        ] {
            for kind in [DescKind::AppRow, DescKind::AppParam, DescKind::ImpRow] {
                assert!(classify_field(kind, field).is_none(), "{kind:?} {field}");
            }
            let access = classify_field(DescKind::ImpParam, field).unwrap();
            assert_eq!(access.scope, FieldScope::Record, "{field}");
            assert!(access.writable, "{field}");
        }
    }

    #[test]
    fn unknown_field_id_is_none_for_every_kind() {
        for kind in ALL_KINDS {
            assert!(classify_field(kind, 0xFFFF).is_none());
        }
    }

    /// New SQL supersedes the text a describe filled these names from, so the
    /// auto-filled ones go and the application's stay. Without this, a later
    /// `SQLBindParameter` marks the record explicitly bound and freezes a stale
    /// identity that `refine_ipd` then refuses to touch.
    #[test]
    fn clearing_auto_filled_udt_names_spares_application_supplied_ones() {
        // The statement's real IPD, per the fixture rule: in production this
        // method is only ever called on `stmt.ipd`.
        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let handle = unsafe { crate::handles::handle_from_raw::<DescHandle>(h.ipd()) };
        {
            let mut state = handle.inner.lock().unwrap();
            state.set_record_count(3, DescKind::ImpParam);
            let described = state.record_mut(1).unwrap();
            described.udt_names = Some(Arc::new(UdtNames {
                type_name: "hierarchyid".to_string(),
                ..Default::default()
            }));
            described.udt_name_claimed = UdtNameClaims::default();
            let chosen = state.record_mut(2).unwrap();
            chosen.udt_names = Some(Arc::new(UdtNames {
                type_name: "Point".to_string(),
                ..Default::default()
            }));
            chosen.udt_name_claimed = UdtNameClaims {
                catalog: true,
                schema: true,
                type_name: true,
                tvp_type_name: false,
            };
            let auto_filled_tvp = state.record_mut(3).unwrap();
            auto_filled_tvp.udt_names = Some(Arc::new(UdtNames {
                tvp_type_name: "Rows".to_string(),
                ..Default::default()
            }));
        }

        handle.clear_auto_filled_udt_names();

        let state = handle.inner.lock().unwrap();
        assert!(state.records[0].udt_names.is_none());
        assert_eq!(state.records[0].udt_name_claimed, UdtNameClaims::default());
        assert!(state.records[2].udt_names.is_none());
        assert_eq!(
            state.records[1].udt_names.as_ref().unwrap().type_name,
            "Point"
        );
    }

    /// The assembly-qualified name is echo-only and no describe in this driver
    /// supplies it (`read_udt_names` skips the column), so writing it must not claim the wire identity - doing so froze a stale
    /// auto-filled name against both the prepare-time clear and a later
    /// describe. The name itself still survives that clear.
    #[test]
    fn the_assembly_name_neither_claims_nor_loses_the_wire_identity() {
        let h = crate::test_support::TestHandles::with_env_dbc_stmt();
        let handle = unsafe { crate::handles::handle_from_raw::<DescHandle>(h.ipd()) };
        {
            let mut state = handle.inner.lock().unwrap();
            state.set_record_count(1, DescKind::ImpParam);
            let record = state.record_mut(1).unwrap();
            record.udt_names = Some(Arc::new(UdtNames {
                type_name: "hierarchyid".to_string(),
                assembly_type_name: "Asm.Point".to_string(),
                ..Default::default()
            }));
            record.udt_name_claimed = UdtNameClaims::default();
        }

        assert_eq!(handle.clear_auto_filled_udt_names(), SQL_SUCCESS);

        let state = handle.inner.lock().unwrap();
        let names = state.records[0].udt_names.as_ref().unwrap();
        assert_eq!(
            names.type_name, "",
            "the auto-filled wire identity must not survive"
        );
        assert_eq!(
            names.assembly_type_name, "Asm.Point",
            "the application's assembly name is not the server's to drop"
        );
    }

    /// The UDT's catalog/schema/type are spelled out in the `sp_executesql`
    /// declaration, so changing one has to orphan a materialized prepared
    /// handle exactly as changing the SQL type would. `update_definition`
    /// decides that by comparing `parameter_definition()`, so the names must
    /// be part of the projection. The assembly-qualified name is excluded: it
    /// never reaches the wire, so rewriting it must not force a re-prepare.
    #[test]
    fn the_udt_name_is_part_of_the_prepared_parameter_definition() {
        let mut record = DescRecord::default_for(DescKind::ImpParam);
        record.concise_type = crate::api::odbc_types::SQL_SS_UDT;
        let without_names = record.parameter_definition();

        record.udt_names = Some(Arc::new(UdtNames {
            catalog: String::new(),
            schema: "dbo".to_string(),
            type_name: "Point".to_string(),
            tvp_type_name: String::new(),
            assembly_type_name: String::new(),
        }));
        let point = record.parameter_definition();
        assert_ne!(without_names, point);

        record
            .udt_names
            .as_mut()
            .map(Arc::make_mut)
            .unwrap()
            .type_name = "Shape".to_string();
        assert_ne!(point, record.parameter_definition());

        record
            .udt_names
            .as_mut()
            .map(Arc::make_mut)
            .unwrap()
            .type_name = "Point".to_string();
        record
            .udt_names
            .as_mut()
            .map(Arc::make_mut)
            .unwrap()
            .assembly_type_name = "Asm.Point".to_string();
        assert_eq!(
            point,
            record.parameter_definition(),
            "the assembly name never reaches the wire, so it cannot invalidate"
        );

        // The same rule from the other direction: a record that carries *only*
        // an assembly name has no wire identity at all, so its projection must
        // stay indistinguishable from a record with no identity. Projecting
        // `Some(("", "", ""))` here orphaned a materialized prepared handle on
        // an `SQL_CA_SS_UDT_ASSEMBLY_TYPE_NAME` write, forcing a re-prepare for
        // a field that never reaches the declaration.
        let mut assembly_only = DescRecord::default_for(DescKind::ImpParam);
        assembly_only.concise_type = crate::api::odbc_types::SQL_SS_UDT;
        assembly_only.udt_names = Some(Arc::new(UdtNames {
            assembly_type_name: "Asm.Point".to_string(),
            ..Default::default()
        }));
        assert_eq!(
            without_names,
            assembly_only.parameter_definition(),
            "an assembly-only record declares nothing, so it must not re-prepare"
        );

        // The same for a record holding only a catalog or only a schema: no
        // type name means no declaration, and `udt_type_name` refuses to
        // execute it. This is the test `refine_ipd` applies as `claimed`, so
        // the two definitions of "has a wire identity" stay identical.
        for partial in [
            UdtNames {
                catalog: "mydb".to_string(),
                ..Default::default()
            },
            UdtNames {
                schema: "dbo".to_string(),
                ..Default::default()
            },
        ] {
            let mut record = DescRecord::default_for(DescKind::ImpParam);
            record.concise_type = crate::api::odbc_types::SQL_SS_UDT;
            record.udt_names = Some(Arc::new(partial));
            assert_eq!(
                without_names,
                record.parameter_definition(),
                "a qualification without a type name declares nothing"
            );
        }

        // A UDT name on a record that does not declare a UDT. The
        // `SQL_CA_SS_UDT_*` fields are writable on any IPD record, but an
        // `int` declaration never mentions them, so the projection must ignore
        // them until the type actually becomes `SQL_SS_UDT` - at which point
        // `sql_type` invalidates and carries the name along.
        let mut scalar = DescRecord::default_for(DescKind::ImpParam);
        scalar.concise_type = crate::api::odbc_types::SQL_INTEGER;
        let scalar_plain = scalar.parameter_definition();
        scalar.udt_names = Some(Arc::new(UdtNames {
            type_name: "Point".to_string(),
            ..Default::default()
        }));
        assert_eq!(
            scalar_plain,
            scalar.parameter_definition(),
            "a UDT name on a non-UDT record changes no declaration"
        );

        // ... and switching that record to a UDT does invalidate, name included.
        scalar.concise_type = crate::api::odbc_types::SQL_SS_UDT;
        assert_ne!(scalar_plain, scalar.parameter_definition());
    }

    #[test]
    fn tvp_type_name_is_part_of_the_prepared_parameter_definition() {
        let mut record = DescRecord::default_for(DescKind::ImpParam);
        record.concise_type = crate::api::odbc_types::SQL_SS_TABLE;
        let without_names = record.parameter_definition();

        record.udt_names = Some(Arc::new(UdtNames {
            type_name: "Point".to_string(),
            tvp_type_name: "OrderList".to_string(),
            ..Default::default()
        }));
        let order_list = record.parameter_definition();
        assert_ne!(without_names, order_list);

        let names = Arc::make_mut(record.udt_names.as_mut().unwrap());
        names.type_name = "Shape".to_string();
        assert_eq!(
            order_list,
            record.parameter_definition(),
            "a UDT type name does not change a TVP declaration"
        );

        let names = Arc::make_mut(record.udt_names.as_mut().unwrap());
        names.tvp_type_name = "OtherRows".to_string();
        assert_ne!(
            order_list,
            record.parameter_definition(),
            "the TVP type name changes the declaration"
        );
    }

    #[test]
    fn new_descriptor_starts_with_no_records_and_default_header() {
        let handle = DescHandle::new(
            DescKind::AppParam,
            SQL_DESC_ALLOC_AUTO,
            std::ptr::null_mut(),
        );
        let state = handle.inner.lock().unwrap();
        assert!(state.records.is_empty());
        assert_eq!(state.header.alloc_type, SQL_DESC_ALLOC_AUTO);
        assert_eq!(state.header.array_size, SQL_ROWSET_SIZE_DEFAULT);
    }

    #[test]
    fn new_explicit_descriptor_reports_alloc_user_on_both_copies() {
        let dbc = 0x1234_usize as *mut c_void;
        let handle = DescHandle::new(DescKind::Ad, SQL_DESC_ALLOC_USER, dbc);
        assert!(handle.is_explicit());
        assert_eq!(handle.parent_dbc, dbc);
        assert_eq!(
            handle.inner.lock().unwrap().header.alloc_type,
            SQL_DESC_ALLOC_USER
        );
    }

    #[test]
    fn set_record_count_grows_with_kind_defaults() {
        let mut state = DescState {
            diag_records: Default::default(),
            header: DescHeader::default(),
            records: Vec::new(),
            data_classification: None,
        };
        state.set_record_count(3, DescKind::AppParam);
        assert_eq!(state.records.len(), 3);
        for record in &state.records {
            assert_eq!(record.concise_type, SQL_C_DEFAULT);
        }

        // Fresh state: growing an IPD default-fills the IPD-specific fields
        // (mixing kinds on one growing state isn't a real scenario — a
        // descriptor's kind never changes after creation).
        let mut ipd_state = DescState {
            diag_records: Default::default(),
            header: DescHeader::default(),
            records: Vec::new(),
            data_classification: None,
        };
        ipd_state.set_record_count(1, DescKind::ImpParam);
        assert_eq!(ipd_state.records.len(), 1);
        assert_eq!(ipd_state.records[0].parameter_type, SQL_PARAM_INPUT);
        assert_eq!(ipd_state.records[0].nullable, SQL_NULLABLE);
    }

    #[test]
    fn set_record_count_shrink_discards_trailing_records_and_preserves_the_rest() {
        let mut state = DescState {
            diag_records: Default::default(),
            header: DescHeader::default(),
            records: Vec::new(),
            data_classification: None,
        };
        state.set_record_count(3, DescKind::AppRow);
        if let Some(r) = state.record_mut(1) {
            r.concise_type = 42;
        }
        state.set_record_count(1, DescKind::AppRow);
        assert_eq!(state.records.len(), 1);
        assert_eq!(state.record(1).unwrap().concise_type, 42);
        assert!(state.record(2).is_none());
    }

    #[test]
    fn record_and_record_mut_reject_zero_and_negative() {
        let mut state = DescState {
            diag_records: Default::default(),
            header: DescHeader::default(),
            records: Vec::new(),
            data_classification: None,
        };
        state.set_record_count(1, DescKind::AppRow);
        assert!(state.record(0).is_none());
        assert!(state.record(-1).is_none());
        assert!(state.record_mut(0).is_none());
    }

    /// `SQL_TYPE_DATE` is the one member of the "datetime family" that does
    /// *not* fold to the verbose `SQL_DATETIME` — verified against
    /// msodbcsql's `GetDescField` (`sqlcdesc.cpp:2226-2236`), which
    /// special-cases it to answer its own concise value, unlike
    /// `SQL_TYPE_TIME`/`SQL_TYPE_TIMESTAMP` which do fold. Getting this wrong
    /// would disagree with `SQLColAttributeW`'s already-verified answer for
    /// a `date` column once an IRD is populated from live metadata
    /// (AB#47437) — see [`super::verbose_type`]'s doc comment.
    #[test]
    fn verbose_type_passes_through_date_but_collapses_time_and_timestamp() {
        let mut record = DescRecord::default_for(DescKind::ImpRow);
        record.concise_type = SQL_TYPE_DATE;
        assert_eq!(record.verbose_type(), SQL_TYPE_DATE);
        record.concise_type = crate::api::odbc_types::SQL_TYPE_TIME;
        assert_eq!(record.verbose_type(), SQL_DATETIME);
        record.concise_type = SQL_TYPE_TIMESTAMP;
        assert_eq!(record.verbose_type(), SQL_DATETIME);
        record.concise_type = crate::api::odbc_types::SQL_INTEGER;
        assert_eq!(record.verbose_type(), crate::api::odbc_types::SQL_INTEGER);
    }
}
