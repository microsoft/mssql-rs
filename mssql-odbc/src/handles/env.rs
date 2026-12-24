// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use super::runtime::RuntimeReaper;
use super::{HandleType, HasObjectType};
use crate::api::odbc_types::{SQL_OV_ODBC3, SQL_OV_ODBC3_80};
use crate::error::{DiagRecord, DiagRecords, HasDiagnostics};

/// ODBC environment attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OdbcVersion {
    /// Not yet set — calls requiring a version will fail with HY010.
    Unset = 0,
    Odbc3 = 3,
    Odbc3_80 = 380,
}

impl OdbcVersion {
    /// Whether the application declared ODBC 3.8, which gates the SQL Server
    /// extended C types (`SQL_C_SS_TIME2`, `SQL_C_SS_TIMESTAMPOFFSET`).
    ///
    /// Default binding resolution and `SQL_CA_SS_VARIANT_TYPE` metadata must
    /// answer this the same way, so both read it here rather than spelling the
    /// comparison out separately (`IS351ORLESSAPP`, `sqlcdesc.cpp:6474`).
    pub(crate) fn uses_3_80_types(self) -> bool {
        self == OdbcVersion::Odbc3_80
    }
}

impl TryFrom<u32> for OdbcVersion {
    type Error = ();

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            SQL_OV_ODBC3 => Ok(OdbcVersion::Odbc3),
            SQL_OV_ODBC3_80 => Ok(OdbcVersion::Odbc3_80),
            _ => Err(()),
        }
    }
}

/// Environment handle
///
/// One ENV is typically allocated per application. It owns connection handles
/// and stores environment-level attributes (ODBC version, connection pooling mode).
///
/// Thread-safety: The `inner` mutex protects mutable state. msodbcsql serializes
/// via an environment-level critical section (Unix) or relies on the Driver
/// Manager (Windows). We always protect with a mutex for safety regardless of platform.
/// `object_type` is set once at construction and never mutated; `inner` protects all mutable state.
#[derive(Debug)]
pub(crate) struct EnvHandle {
    pub(crate) object_type: HandleType,
    pub(crate) inner: Mutex<EnvState>,
    /// Receives this ENV's connection runtimes as they are freed. DBCs hold it
    /// weakly, so freeing the ENV drops it and joins every runtime retired to it.
    pub(crate) reaper: Arc<RuntimeReaper>,
}

/// Mutable state within an environment handle, protected by `inner`.
#[derive(Debug)]
pub(crate) struct EnvState {
    pub(crate) diag_records: DiagRecords,
    pub(crate) odbc_version: OdbcVersion,
    #[allow(dead_code)]
    pub(crate) output_nts: bool,
    /// Active child DBC handles
    pub(crate) connections: Vec<*mut c_void>,
}

impl HasDiagnostics for EnvState {
    fn diag_records(&self) -> &[DiagRecord] {
        &self.diag_records
    }
    fn diag_records_mut(&mut self) -> &mut DiagRecords {
        &mut self.diag_records
    }
}

impl EnvHandle {
    pub(crate) fn new() -> Self {
        Self {
            object_type: HandleType::Env,
            inner: Mutex::new(EnvState {
                diag_records: Default::default(),
                odbc_version: OdbcVersion::Unset,
                output_nts: true, // SQL_ATTR_OUTPUT_NTS defaults to SQL_TRUE
                connections: Vec::new(),
            }),
            reaper: Arc::default(),
        }
    }
}

impl HasObjectType for EnvHandle {
    fn object_type_mut(&mut self) -> &mut HandleType {
        &mut self.object_type
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handles::new_connection_runtime;
    use crate::handles::runtime::tests::park_blocking_task;

    /// Guards the gate that `SQL_CA_SS_VARIANT_TYPE` metadata and default
    /// binding resolution both read: if the two ever disagree, a variant
    /// column reports a C type the driver will not then accept in a bind.
    #[test]
    fn only_odbc_3_80_uses_the_extended_c_types() {
        assert!(!OdbcVersion::Unset.uses_3_80_types());
        assert!(!OdbcVersion::Odbc3.uses_3_80_types());
        assert!(OdbcVersion::Odbc3_80.uses_3_80_types());
    }

    #[test]
    fn only_supported_odbc_3_versions_are_representable() {
        assert_eq!(OdbcVersion::try_from(SQL_OV_ODBC3), Ok(OdbcVersion::Odbc3));
        assert_eq!(
            OdbcVersion::try_from(SQL_OV_ODBC3_80),
            Ok(OdbcVersion::Odbc3_80)
        );
        assert_eq!(OdbcVersion::try_from(2), Err(()));
        assert_eq!(OdbcVersion::try_from(0), Err(()));
        assert_eq!(OdbcVersion::try_from(u32::MAX), Err(()));
    }

    /// Both halves of the per-connection contract through the real teardown
    /// path: freeing a connection must not wait for blocking work its runtime
    /// abandoned (a stuck `getaddrinfo` would hang `SQLFreeHandle(DBC)`), and
    /// freeing the ENV must, or the host may unload the DLL under it (AB#47831).
    #[test]
    fn a_freed_connection_runtime_is_joined_by_its_env_not_by_the_free() {
        let env = EnvHandle::new();
        let runtime = new_connection_runtime(Arc::downgrade(&env.reaper))
            .expect("failed to create connection runtime for test");
        let task = park_blocking_task(&runtime);

        drop(runtime);
        assert!(
            !task.finished(),
            "freeing a connection waited for its blocking work"
        );

        task.release();
        drop(env);
        assert!(
            task.finished(),
            "freeing the ENV returned while a retired connection's blocking work was running"
        );
    }
}
