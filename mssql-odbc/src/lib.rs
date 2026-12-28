// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

pub mod api;
mod auth;
mod connection;
mod conversion;
mod error;
mod handles;
mod params;
mod tracing_init;

// Internal parse/convert helpers re-exposed as safe wrappers for coverage-guided
// fuzzing (see `fuzz/`). The `fuzzing` cfg is set only by cargo-fuzz, so the
// shipped driver's FFI surface is unchanged.
#[cfg(fuzzing)]
pub mod fuzz_support;

#[cfg(test)]
pub(crate) mod test_support;

pub(crate) use tracing_init::init_tracing;

/// Initializes tracing and wraps an FFI entry-point body in `catch_unwind` so
/// a Rust panic crossing the C ABI is converted into `SQL_ERROR` rather than
/// unwinding into C (which is undefined behaviour). `$name` is the SQL
/// function's display name. The entry event runs after correlation is installed;
/// the scope outlives panic conversion and the return event, even when the body
/// frees the handle. A disabled sink never resolves the handle or enters TLS.
///
/// The wrappers for the per-row and per-execute APIs (`SQLGetData`,
/// `SQLDescribeColW`, `SQLColAttributeW`, `SQLFetch`, `SQLFetchScroll`,
/// `SQLNumResultCols`, `SQLExecute`, `SQLExecDirectW`) are `#[inline(always)]`.
/// Otherwise each build decides afresh whether an export holds this body or is
/// a thunk that calls it; on Windows x64 that thunk adds an EH frame and a
/// 16-byte copy of the 8-byte stack arguments, which defeats store forwarding
/// (3-11 ns per call). Inlining every wrapper measured 1-4% slower on the
/// GetData rows, so only the hot set is pinned. The Windows perf lab
/// (`mssql-odbc-bench/perf-lab/run-benchmarks.ps1`) warns when a pinned export
/// of the candidate driver is a thunk, and an A/B run rejects it.
macro_rules! ffi_entry {
    ($name:literal, $handle:expr, $entry:expr, $body:expr $(,)?) => {{
        if ::mssql_tds::trace_context::enabled() {
            let body = || {
                $entry;
                $body
            };
            // SAFETY: forwarded from the enclosing ODBC API's handle contract.
            unsafe {
                $crate::traced_entry($name, $handle, body, |ret, panicked| {
                    $crate::ffi_entry!(@report $name, ret, panicked)
                })
            }
        } else {
            let result = ::std::panic::catch_unwind(|| {
                $crate::init_tracing();
                $entry;
                $body
            });
            let (ret, panicked) = $crate::settle(result);
            // The first call's `init_tracing` can install the sink inside the body.
            if ::mssql_tds::trace_context::enabled() {
                $crate::report_guarded(|| $crate::ffi_entry!(@report $name, ret, panicked));
            } else {
                $crate::ffi_entry!(@report $name, ret, panicked);
            }
            ret
        }
    }};
    (@report $name:literal, $ret:expr, $panicked:expr) => {{
        let ret = $ret;
        if $panicked {
            ::tracing::error!(concat!($name, ": panic caught at FFI boundary"));
        }
        if $crate::tracing_init::starts_execution($name) {
            ::tracing::debug!(?ret, concat!($name, " returning"));
        } else {
            ::tracing::trace!(?ret, concat!($name, " returning"));
        }
    }};
}
pub(crate) use ffi_entry;

// Separating the guard's unwind cleanup from the disabled path avoids inflating
// the few-nanosecond buffered/attribute APIs when no trace sink is installed.
// Windows release SQLGetEnvAttr: 11.3 ns baseline, about 13 ns with this split,
// versus 17.0 ns with the optional guard inside the common catch_unwind.
///
/// # Safety
/// A live `handle` and its parent must remain allocated until `body` starts;
/// the body may free them under its own ODBC lifetime contract.
#[cold]
unsafe fn traced_entry(
    name: &'static str,
    handle: api::odbc_types::SqlHandle,
    body: impl FnOnce() -> api::odbc_types::SqlReturn,
    report: impl FnOnce(api::odbc_types::SqlReturn, bool),
) -> api::odbc_types::SqlReturn {
    let mut scope = None;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        init_tracing();
        if !handles::process_is_shutting_down() {
            scope = Some(unsafe { tracing_init::context_for(handle, name) }.enter());
        }
        body()
    }));
    let (ret, panicked) = settle(result);
    // The same guard as `report_guarded`, inlined because every traced call
    // runs it: the cold call cost about 8 ns per call (Windows release
    // SQLGetEnvAttr at the default trace level: 99.2 ns, 91.4 ns inlined).
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        report(ret, panicked);
        drop(scope);
    }));
    ret
}

/// An entry point's return code, and whether its body panicked.
fn settle(
    result: std::thread::Result<api::odbc_types::SqlReturn>,
) -> (api::odbc_types::SqlReturn, bool) {
    match result {
        Ok(rc) => (rc, false),
        Err(_) => (api::odbc_types::SQL_ERROR, true),
    }
}

/// Runs trace work that must not unwind: a call's reporting once its result is
/// settled, where a panic inside the trace pipeline must neither unwind into C
/// nor turn a completed call, such as a free that already released its handle,
/// into a failure (AB#50473), and trace work in a thread-local destructor,
/// where a panic aborts the process.
#[cold]
fn report_guarded(report: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(report));
}
