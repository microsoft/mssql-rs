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

// Miri on Windows runs `System`'s own over-aligned `dealloc`, which reads its
// header outside the Box's Stacked Borrows range and fails every test at exit.
#[cfg(all(test, not(miri)))]
#[global_allocator]
static ALLOCATOR: test_support::CountingAllocator = test_support::CountingAllocator;

pub(crate) use tracing_init::init_tracing;

/// Initializes tracing and wraps an FFI entry-point body in `catch_unwind` so
/// a Rust panic crossing the C ABI is converted into `SQL_ERROR` rather than
/// unwinding into C (which is undefined behaviour). `$name` is the SQL
/// function's display name. The entry event runs after correlation is installed;
/// the scope outlives panic conversion and the return event, even when the body
/// frees the handle. A disabled sink never resolves the handle or enters TLS.
macro_rules! ffi_entry {
    ($name:literal, $handle:expr, $entry:expr, $body:expr $(,)?) => {{
        let entered = if ::mssql_tds::trace_context::enabled() {
            // SAFETY: forwarded from the enclosing ODBC API's handle contract.
            unsafe { $crate::enter_traced_scope($name, $handle) }
        } else {
            ::std::result::Result::Ok($crate::TracedScope::NONE)
        };
        match entered {
            ::std::result::Result::Ok(_scope) => {
                let result = ::std::panic::catch_unwind(|| {
                    $crate::init_tracing();
                    $entry;
                    $body
                });
                $crate::ffi_entry!(@finish $name, result)
            }
            ::std::result::Result::Err(()) => {
                let failed: ::std::result::Result<$crate::api::odbc_types::SqlReturn, ()> =
                    ::std::result::Result::Err(());
                $crate::ffi_entry!(@finish $name, failed)
            }
        }
    }};
    (@finish $name:literal, $result:expr) => {{
        let ret = match $result {
            ::std::result::Result::Ok(rc) => rc,
            ::std::result::Result::Err(_) => {
                ::tracing::error!(concat!($name, ": panic caught at FFI boundary"));
                $crate::api::odbc_types::SQL_ERROR
            }
        };
        if $crate::tracing_init::starts_execution($name) {
            ::tracing::debug!(?ret, concat!($name, " returning"));
        } else {
            ::tracing::trace!(?ret, concat!($name, " returning"));
        }
        ret
    }};
}
pub(crate) use ffi_entry;

/// Pointer-sized RAII scope for FFI trace correlation.
///
/// Keeping `$body` at a single call site lets LLVM inline small ODBC entry
/// points (such as `SQLDescribeColW` and `SQLGetData`), while boxing the cold
/// guard keeps the disabled fast path to a null pointer check and ensures TLS
/// cleanup still runs if the finish path unwinds.
pub(crate) struct TracedScope(Option<Box<mssql_tds::trace_context::Guard>>);

impl TracedScope {
    pub(crate) const NONE: Self = Self(None);
}

impl Drop for TracedScope {
    #[inline]
    fn drop(&mut self) {
        if let Some(guard) = self.0.take() {
            exit_traced_scope(guard);
        }
    }
}

#[cold]
#[inline(never)]
fn exit_traced_scope(guard: Box<mssql_tds::trace_context::Guard>) {
    drop(guard);
}

/// Installs the handle's trace correlation context for an FFI call.
///
/// # Safety
/// A live `handle` and its parent must remain allocated for the duration of
/// this call; the caller's body may free them afterward under its own ODBC
/// lifetime contract.
#[cold]
#[inline(never)]
pub(crate) unsafe fn enter_traced_scope(
    name: &'static str,
    handle: api::odbc_types::SqlHandle,
) -> Result<TracedScope, ()> {
    std::panic::catch_unwind(|| {
        init_tracing();
        if handles::process_is_shutting_down() {
            TracedScope::NONE
        } else {
            // SAFETY: upheld by caller.
            let guard = unsafe { tracing_init::context_for(handle, name) }.enter();
            TracedScope(Some(Box::new(guard)))
        }
    })
    .map_err(|_| ())
}
