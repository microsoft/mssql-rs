// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! File and stderr trace sinks for the ODBC driver.
//!
//! Rotation is bounded, but **nothing is ever deleted**: there is no retention
//! policy, no file cap and no age-based cleanup. A cleanup pass scanning the
//! trace directory cannot tell its own files from those of another process
//! writing to the same directory, so it risks destroying diagnostics belonging
//! to a concurrently running or longer-lived instance — exactly when they
//! matter most. Rotation therefore bounds only the size of an individual file,
//! so each one stays openable, searchable and attachable to a bug report.
//! Total output is bounded by the operator, who owns reclaiming the space; see
//! the tracing section of `mssql-odbc/docs/driver-guide.md` (AB#48091).

use chrono::Utc;
use std::any::TypeId;
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::fmt;
use std::fs::{OpenOptions, create_dir_all, remove_file};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, Once, Weak};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Metadata, Subscriber};
use tracing_core::span::Current;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

static INIT_TRACING: Once = Once::new();
static TRACE_FILE_WRITER: Mutex<Option<Weak<TraceFileWriter>>> = Mutex::new(None);

const ENV_TRACE: &str = "MSSQL_TDS_TRACE";
const ENV_TRACE_LEVEL: &str = "MSSQL_TDS_TRACE_LEVEL";
const ENV_TRACE_DIR: &str = "MSSQL_TDS_TRACE_DIR";
const ENV_TRACE_MAX_FILE_SIZE_MB: &str = "MSSQL_TDS_TRACE_MAX_FILE_SIZE_MB";
const DEFAULT_TRACE_LEVEL: &str = "warn";
const LOG_FILE_PREFIX: &str = "mssql_tds_trace";
const MAX_FILENAME_ATTEMPTS: u32 = 100;
const DEFAULT_MAX_FILE_SIZE_MB: u64 = 100;
const MAX_FILE_SIZE_MB: u64 = 1024;

const REGISTRY_ARMED: u8 = 1;
const SPAN_ARMED: u8 = 2;
const EVENT_ARMED: u8 = 4;
const TORN_DOWN: u8 = 8;
const DRAINING: u8 = 16;

thread_local! {
    // No destructor, so it stays readable after the thread's other
    // thread-locals have been destroyed.
    static TEARDOWN_STATE: Cell<u8> = const { Cell::new(0) };
    static TRACE_THREAD_ID: Cell<u64> = const { Cell::new(0) };
    static REGISTRY_SENTINEL: RegistrySentinel =
        const { RegistrySentinel(RefCell::new(Vec::new())) };
    static SPAN_SENTINEL: TeardownSentinel = const { TeardownSentinel };
    static EVENT_SENTINEL: TeardownSentinel = const { TeardownSentinel };
}

static NEXT_TRACE_THREAD_ID: AtomicU64 = AtomicU64::new(1);

/// Numbers the thread in trace lines. std's `thread::current` panics once the
/// thread's handle is destroyed, and a thread's first trace can come after
/// that with no sentinel fired: from an `atexit` handler on macOS, whose
/// `exit` destroys the thread's thread-locals first, or from a pthread-key
/// destructor that runs after std's cleanup key (AB#50473).
fn trace_thread_id() -> u64 {
    let id = TRACE_THREAD_ID.get();
    if id != 0 {
        return id;
    }
    let id = NEXT_TRACE_THREAD_ID.fetch_add(1, AtomicOrdering::Relaxed);
    TRACE_THREAD_ID.set(id);
    id
}

/// Allocating an id here registers the `thread_local` crate's per-thread id
/// destructor, which the span registry's span stack and the filter's span
/// scope share, before the registry sentinel.
static THREAD_ID_PROBE: thread_local::ThreadLocal<()> = thread_local::ThreadLocal::new();

/// Marks the thread torn down when its thread-local destructors reach it.
/// Destructors run in reverse registration order (glibc `__call_tls_dtors`,
/// and std's own destructor list elsewhere), so a sentinel registered after
/// the thread-locals a path uses is destroyed before any of them. A key is
/// registered once per thread, so each subscriber thread-local is covered by
/// a sentinel armed right after the path that first registers it.
struct TeardownSentinel;

impl Drop for TeardownSentinel {
    fn drop(&mut self) {
        TEARDOWN_STATE.set(TEARDOWN_STATE.get() | TORN_DOWN);
    }
}

/// Also records the spans entered on the thread, innermost last. A span can
/// stay entered past the sentinels, held by a thread-local destroyed after
/// them, and its exit is then dropped. The span stack and the filter's span
/// scope are `thread_local` storage that passes, uncleared, to the next thread
/// reusing the id, where a scope left behind enables events the filter
/// excludes. So the destructor exits those spans while that storage is alive.
struct RegistrySentinel(RefCell<Vec<Id>>);

impl Drop for RegistrySentinel {
    fn drop(&mut self) {
        let entered = std::mem::take(self.0.get_mut());
        if !entered.is_empty() {
            TEARDOWN_STATE.set(TEARDOWN_STATE.get() | DRAINING);
            // The gate is only installed as the global default.
            crate::report_guarded(|| {
                tracing::dispatcher::get_default(|dispatch| {
                    for id in entered.iter().rev() {
                        dispatch.exit(id);
                    }
                });
            });
        }
        TEARDOWN_STATE.set((TEARDOWN_STATE.get() & !DRAINING) | TORN_DOWN);
    }
}

/// Whether tracing may touch this thread's thread-locals. A host can call the
/// driver after they are destroyed — `exit` on glibc and macOS destroys them
/// before the `atexit` handlers and static destructors that free a host's ENV
/// — and the subscriber's own thread-locals then panic on access (AB#50473).
pub(crate) fn thread_can_trace() -> bool {
    TEARDOWN_STATE.get() & TORN_DOWN == 0
}

/// Registers `sentinel` once per thread, after `register_first` has registered
/// the thread-locals it covers.
fn arm_sentinel<T: 'static>(
    armed: u8,
    sentinel: &'static std::thread::LocalKey<T>,
    register_first: impl FnOnce(),
) {
    if TEARDOWN_STATE.get() & (armed | TORN_DOWN) == 0 {
        register_first();
        if sentinel.try_with(|_| ()).is_ok() {
            TEARDOWN_STATE.set(TEARDOWN_STATE.get() | armed);
        }
    }
}

fn arm_registry_sentinel() {
    arm_sentinel(REGISTRY_ARMED, &REGISTRY_SENTINEL, || {
        let _ = THREAD_ID_PROBE.get_or_default();
    });
}

/// Covers the span store's per-thread registration (`sharded-slab`), made by
/// the first span created or closed on the thread.
fn arm_span_sentinel() {
    arm_sentinel(SPAN_ARMED, &SPAN_SENTINEL, || ());
}

/// Covers the fmt layer's buffer, which the formatter runs inside.
fn arm_event_sentinel() {
    arm_sentinel(EVENT_ARMED, &EVENT_SENTINEL, || ());
}

/// Outermost subscriber: drops spans and events on a thread that can no
/// longer trace, before any layer touches its thread-local state. Callsites
/// the filter enables become `sometimes`, so each use asks `enabled`; disabled
/// callsites stay `never` and cost nothing.
struct ThreadTeardownGate<S>(S);

impl<S: Subscriber> Subscriber for ThreadTeardownGate<S> {
    fn on_register_dispatch(&self, subscriber: &tracing::Dispatch) {
        self.0.on_register_dispatch(subscriber);
    }

    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        let interest = self.0.register_callsite(metadata);
        if interest.is_never() {
            interest
        } else {
            Interest::sometimes()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        if !thread_can_trace() {
            return false;
        }
        arm_registry_sentinel();
        self.0.enabled(metadata)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        self.0.max_level_hint()
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        let id = self.0.new_span(span);
        arm_span_sentinel();
        id
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        self.0.record(span, values);
    }

    fn record_follows_from(&self, span: &Id, follows: &Id) {
        self.0.record_follows_from(span, follows);
    }

    fn event_enabled(&self, event: &Event<'_>) -> bool {
        self.0.event_enabled(event)
    }

    fn event(&self, event: &Event<'_>) {
        self.0.event(event);
    }

    // A span created while the thread could trace may still be entered or
    // exited afterwards, for example when a stored span is dropped during
    // late cleanup; the registry's span stack is one of the destroyed locals.
    // An exit whose enter was tracked is forwarded while the registry sentinel
    // is alive, since the span stack and filter scope it unwinds outlive that
    // sentinel. Deferring it would let the span close first, after which the
    // filter no longer recognizes it and leaves its scope behind. The registry
    // sentinel exits spans still entered when it is destroyed.
    fn enter(&self, span: &Id) {
        if thread_can_trace() {
            arm_registry_sentinel();
            let _ =
                REGISTRY_SENTINEL.try_with(|sentinel| sentinel.0.borrow_mut().push(span.clone()));
            self.0.enter(span);
        }
    }

    fn exit(&self, span: &Id) {
        let can_trace = thread_can_trace();
        if can_trace {
            arm_registry_sentinel();
        }
        let tracked = TEARDOWN_STATE.get() & REGISTRY_ARMED != 0
            && REGISTRY_SENTINEL
                .try_with(|sentinel| {
                    let mut entered = sentinel.0.borrow_mut();
                    entered
                        .iter()
                        .rposition(|id| id == span)
                        .map(|index| entered.remove(index))
                        .is_some()
                })
                .unwrap_or(false);
        if can_trace || tracked || TEARDOWN_STATE.get() & DRAINING != 0 {
            self.0.exit(span);
        }
    }

    fn clone_span(&self, id: &Id) -> Id {
        self.0.clone_span(id)
    }

    fn try_close(&self, id: Id) -> bool {
        let closed = self.0.try_close(id);
        if closed {
            arm_span_sentinel();
        }
        closed
    }

    fn current_span(&self) -> Current {
        self.0.current_span()
    }

    unsafe fn downcast_raw(&self, id: TypeId) -> Option<*const ()> {
        if id == TypeId::of::<Self>() {
            Some(std::ptr::from_ref(self).cast())
        } else {
            unsafe { self.0.downcast_raw(id) }
        }
    }
}

struct LogFormatter;

impl<S, N> FormatEvent<S, N> for LogFormatter
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    N: for<'writer> FormatFields<'writer> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let timestamp = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        arm_event_sentinel();
        let metadata = event.metadata();

        write!(
            writer,
            "{timestamp}, {}, {}, {}, ",
            trace_thread_id(),
            metadata.level(),
            metadata.target()
        )?;
        let correlation = mssql_tds::trace_context::snapshot();
        if let Some(dbc) = correlation.dbc {
            write!(writer, "dbc={dbc} ")?;
        }
        if let Some(cid) = correlation.cid {
            let mut buffer = uuid::Uuid::encode_buffer();
            write!(
                writer,
                "cid={} ",
                cid.hyphenated().encode_upper(&mut buffer)
            )?;
        } else {
            write!(writer, "cid=- ")?;
        }
        if let Some(stmt) = correlation.stmt {
            write!(writer, "stmt={stmt} ")?;
        }
        if let Some(exec) = correlation.exec {
            write!(writer, "exec={exec} ")?;
        }
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

struct TraceFileWriter {
    state: Mutex<TraceFileState>,
    max_file_size: u64,
    #[cfg(test)]
    open_count: std::sync::atomic::AtomicU32,
}

struct TraceFileState {
    base_path: PathBuf,
    path: PathBuf,
    file: Option<std::fs::File>,
    bytes_written: u64,
    next_rotation: u32,
}

impl TraceFileState {
    /// Adds `written` to the rollover counter, saturating.
    ///
    /// `usize` is never wider than `u64` on a supported target, so the
    /// `u64::MAX` arm is unreachable today. Taking the checked conversion
    /// anyway keeps the counter from under-counting — and so from skipping a
    /// rollover — rather than silently truncating if that ever stops holding.
    fn record_written(&mut self, written: usize) {
        self.bytes_written = self
            .bytes_written
            .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
    }
}

#[derive(Clone)]
struct SharedTraceFileWriter(Arc<TraceFileWriter>);

impl TraceFileWriter {
    fn new(path: PathBuf, file: std::fs::File, max_file_size: u64) -> Self {
        Self {
            state: Mutex::new(TraceFileState {
                base_path: path.clone(),
                path,
                file: Some(file),
                bytes_written: 0,
                next_rotation: 1,
            }),
            max_file_size,
            #[cfg(test)]
            open_count: std::sync::atomic::AtomicU32::new(1),
        }
    }

    fn state(&self) -> MutexGuard<'_, TraceFileState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn close(&self) {
        self.state().file.take();
    }

    fn rotate_if_needed(&self, state: &mut TraceFileState) {
        if state.bytes_written < self.max_file_size {
            return;
        }

        match reserve_rotated_trace_file(&state.base_path, &mut state.next_rotation) {
            Ok((path, file)) => {
                state.file = Some(file);
                state.path = path;
                state.bytes_written = 0;
            }
            Err(error) => {
                report(format_args!(
                    "[mssql-odbc] ERROR: could not rotate trace file {:?}: {error}. Continuing in the current file.",
                    state.path
                ));
                // Retry at most once per `max_file_size` bytes. Leaving the counter
                // at or above the threshold would make every later event re-attempt
                // rotation, turning a persistent failure (full or read-only volume)
                // into a burst of failed file-creation syscalls per trace write.
                state.bytes_written = 0;
            }
        }
    }
}

enum TraceWriter<'writer> {
    Cached {
        state: MutexGuard<'writer, TraceFileState>,
    },
    Transient {
        file: std::fs::File,
        state: MutexGuard<'writer, TraceFileState>,
    },
    Sink(io::Sink),
}

impl Write for TraceWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Cached { state } => {
                let written = state
                    .file
                    .as_mut()
                    .ok_or_else(|| io::Error::other("trace file is closed"))?
                    .write(buf)?;
                state.record_written(written);
                Ok(written)
            }
            Self::Transient { file, state } => {
                let written = file.write(buf)?;
                state.record_written(written);
                Ok(written)
            }
            Self::Sink(sink) => sink.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Cached { state } => state
                .file
                .as_mut()
                .ok_or_else(|| io::Error::other("trace file is closed"))?
                .flush(),
            Self::Transient { file, .. } => file.flush(),
            Self::Sink(sink) => sink.flush(),
        }
    }
}

impl<'writer> MakeWriter<'writer> for SharedTraceFileWriter {
    type Writer = TraceWriter<'writer>;

    fn make_writer(&'writer self) -> Self::Writer {
        if crate::handles::process_is_shutting_down() {
            return TraceWriter::Sink(io::sink());
        }

        let state = self.0.state();
        let has_live_env = crate::handles::live_env_count() != 0;
        self.make_writer_for_env_state(state, has_live_env)
    }
}

impl SharedTraceFileWriter {
    fn make_writer_for_env_state<'writer>(
        &'writer self,
        mut state: MutexGuard<'writer, TraceFileState>,
        has_live_env: bool,
    ) -> TraceWriter<'writer> {
        self.0.rotate_if_needed(&mut state);

        if !has_live_env {
            state.file.take();
            return match OpenOptions::new().append(true).open(&state.path) {
                Ok(file) => TraceWriter::Transient { file, state },
                Err(error) => {
                    report(format_args!(
                        "[mssql-odbc] ERROR: could not reopen trace file {:?}: {error}",
                        state.path
                    ));
                    TraceWriter::Sink(io::sink())
                }
            };
        }

        if state.file.is_none() {
            match OpenOptions::new().append(true).open(&state.path) {
                Ok(reopened) => {
                    state.file = Some(reopened);
                    #[cfg(test)]
                    self.0
                        .open_count
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Err(error) => {
                    report(format_args!(
                        "[mssql-odbc] ERROR: could not reopen trace file {:?}: {error}",
                        state.path
                    ));
                    return TraceWriter::Sink(io::sink());
                }
            }
        }
        TraceWriter::Cached { state }
    }
}

pub(crate) fn close_trace_file() {
    if crate::handles::process_is_shutting_down() {
        return;
    }

    let writer = TRACE_FILE_WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .and_then(Weak::upgrade);
    if let Some(writer) = writer {
        writer.close();
    }
}

pub(crate) fn init_tracing() {
    init_tracing_once(
        &INIT_TRACING,
        crate::handles::process_is_shutting_down,
        install_tracing,
    );
}

/// Every FFI call runs this, so the completed case must stay one load. The
/// loader probe guards only the initialization: a `call_once` during
/// `DLL_PROCESS_DETACH` could wait forever on a `Once` left RUNNING by a thread
/// the loader terminated, or start installing a sink mid-teardown. A completed
/// `Once` does neither (its check is the same acquire load `call_once` begins
/// with), so it skips the probe, which costs an `ntdll` call on Windows.
/// Incomplete and poisoned states still consult it.
#[inline(always)]
fn init_tracing_once(
    once: &Once,
    process_is_shutting_down: impl FnOnce() -> bool,
    install: impl FnOnce(),
) {
    if once.is_completed() || process_is_shutting_down() {
        return;
    }
    once.call_once(install);
}

fn install_tracing() {
    let enabled = std::env::var(ENV_TRACE)
        .map(|value| value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    if !enabled {
        return;
    }

    let trace_dir = std::env::var_os(ENV_TRACE_DIR);
    let result = match trace_dir {
        Some(dir) => init_file_tracing(dir),
        None => init_stderr_tracing(),
    };

    if let Err(error) = result {
        report(format_args!("[mssql-odbc] ERROR: {error}"));
    } else {
        mssql_tds::trace_context::enable();
    }
}

pub(crate) fn starts_execution(api: &str) -> bool {
    matches!(
        api,
        "SQLExecute"
            | "SQLExecDirectW"
            | "SQLDescribeParam"
            | "SQLTablesW"
            | "SQLColumnsW"
            | "SQLPrimaryKeysW"
            | "SQLForeignKeysW"
            | "SQLStatisticsW"
            | "SQLSpecialColumnsW"
            | "SQLProceduresW"
            | "SQLGetTypeInfoW"
    )
}

fn continues_execution(api: &str) -> bool {
    matches!(
        api,
        "SQLFetch"
            | "SQLFetchScroll"
            | "SQLGetData"
            | "SQLMoreResults"
            | "SQLRowCount"
            | "SQLNumResultCols"
            | "SQLDescribeColW"
            | "SQLColAttributeW"
            | "SQLParamData"
            | "SQLPutData"
            | "SQLCloseCursor"
            | "SQLFreeStmt(SQL_CLOSE)"
    )
}

/// The registry check permits stale/null handles on diagnostics and free paths
/// without dereferencing them. Live handles remain subject to the API's
/// existing lifetime contract. No handle lock is acquired for correlation.
///
/// # Safety
/// A live `handle` and its parent must remain allocated through this call.
pub(crate) unsafe fn context_for(
    handle: crate::api::odbc_types::SqlHandle,
    api: &str,
) -> mssql_tds::trace_context::Context {
    use crate::handles::{DbcHandle, DescHandle, HandleType, StmtHandle, handle_from_raw};
    use mssql_tds::trace_context::Context;

    match crate::handles::live_type(handle) {
        Some(HandleType::Dbc) => {
            let dbc = unsafe { handle_from_raw::<DbcHandle>(handle) };
            let context = Context::connection(Arc::clone(&dbc.trace));
            if matches!(api, "SQLConnectW" | "SQLDriverConnectW") {
                context.pending_connection()
            } else {
                context
            }
        }
        Some(HandleType::Stmt) => {
            let stmt = unsafe { handle_from_raw::<StmtHandle>(handle) };
            let context = Context::connection(Arc::clone(&stmt.parent_dbc().trace));
            match &stmt.trace {
                Some(trace) => {
                    let context = context.statement(Arc::clone(trace), starts_execution(api));
                    if !starts_execution(api) && !continues_execution(api) {
                        // SQLCancel binds its target under the cancellation
                        // lock. Other non-continuations never inherit exec.
                        context.without_execution()
                    } else {
                        context
                    }
                }
                None => context,
            }
        }
        Some(HandleType::Desc) => {
            let desc = unsafe { handle_from_raw::<DescHandle>(handle) };
            let dbc = unsafe { handle_from_raw::<DbcHandle>(desc.parent_dbc) };
            Context::connection(Arc::clone(&dbc.trace))
        }
        _ => Context::default(),
    }
}

fn trace_filter() -> EnvFilter {
    let level = std::env::var(ENV_TRACE_LEVEL).unwrap_or_else(|_| DEFAULT_TRACE_LEVEL.into());
    EnvFilter::try_new(level.as_str()).unwrap_or_else(|error| {
        report(format_args!(
            "[mssql-odbc] ERROR: Invalid {ENV_TRACE_LEVEL} value '{level}': {error}. Falling back to '{DEFAULT_TRACE_LEVEL}'."
        ));
        EnvFilter::new(DEFAULT_TRACE_LEVEL)
    })
}

fn install_subscriber<W>(filter: EnvFilter, writer: W) -> Result<(), String>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    ThreadTeardownGate(
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(writer)
            .event_format(LogFormatter)
            .finish(),
    )
    .try_init()
    .map_err(|error| format!("could not install tracing subscriber: {error}"))
}

fn init_stderr_tracing() -> Result<(), String> {
    install_subscriber(trace_filter(), std::io::stderr)
}

fn init_file_tracing(dir: OsString) -> Result<(), String> {
    if dir.is_empty() {
        return Err(format!("{ENV_TRACE_DIR} must not be empty"));
    }

    let dir = prepare_trace_directory(PathBuf::from(dir))?;
    let max_file_size_mb = bounded_env_u64(
        ENV_TRACE_MAX_FILE_SIZE_MB,
        DEFAULT_MAX_FILE_SIZE_MB,
        1,
        MAX_FILE_SIZE_MB,
    );

    let timestamp = Utc::now().format("%Y%m%d%H%M%S%3f").to_string();
    let (log_path, file) = reserve_trace_file(&dir, &timestamp, std::process::id())
        .map_err(|error| format!("could not create a trace file in {dir:?}: {error}"))?;
    let writer = Arc::new(TraceFileWriter::new(
        log_path.clone(),
        file,
        max_file_size_mb * 1024 * 1024,
    ));

    let init_result =
        install_subscriber(trace_filter(), SharedTraceFileWriter(Arc::clone(&writer)));
    if let Err(error) = init_result {
        let _ = remove_file(&log_path);
        return Err(error);
    }
    *TRACE_FILE_WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::downgrade(&writer));
    writer.close();

    report(format_args!("[mssql-odbc] Tracing to {log_path:?}"));
    Ok(())
}

/// Validates an operator-supplied bound, falling back to `default` for
/// anything unparseable or outside `min..=max`.
///
/// Split out of [`bounded_env_u64`] so the validation can be tested without
/// mutating the process environment: `set_var` is unsound while any other
/// thread may touch the environment, and the test harness runs tests
/// concurrently with others in this crate that read environment variables.
fn bounded_value(name: &str, value: &str, default: u64, min: u64, max: u64) -> u64 {
    match value.parse::<u64>() {
        Ok(parsed) if (min..=max).contains(&parsed) => parsed,
        _ => {
            report(format_args!(
                "[mssql-odbc] ERROR: Invalid {name} value '{value}'; expected an integer from {min} through {max}. Falling back to {default}."
            ));
            default
        }
    }
}

fn bounded_env_u64(name: &str, default: u64, min: u64, max: u64) -> u64 {
    match std::env::var(name) {
        Ok(value) => bounded_value(name, &value, default, min, max),
        Err(std::env::VarError::NotPresent) => default,
        Err(error) => {
            report(format_args!(
                "[mssql-odbc] ERROR: Could not read {name}: {error}. Falling back to {default}."
            ));
            default
        }
    }
}

fn prepare_trace_directory(dir: PathBuf) -> Result<PathBuf, String> {
    let absolute_dir = if dir.is_absolute() {
        dir
    } else {
        std::env::current_dir()
            .map_err(|error| format!("could not resolve {ENV_TRACE_DIR}: {error}"))?
            .join(dir)
    };
    create_dir_all(&absolute_dir)
        .map_err(|error| format!("could not create trace directory {absolute_dir:?}: {error}"))?;
    let resolved_dir = absolute_dir
        .canonicalize()
        .map_err(|error| format!("could not resolve trace directory {absolute_dir:?}: {error}"))?;

    if !resolved_dir.is_dir() {
        return Err(format!(
            "{ENV_TRACE_DIR} is not a directory: {resolved_dir:?}"
        ));
    }

    validate_trace_directory(&resolved_dir)?;
    Ok(resolved_dir)
}

fn reserve_trace_file(
    dir: &Path,
    timestamp: &str,
    pid: u32,
) -> io::Result<(PathBuf, std::fs::File)> {
    for attempt in 0..MAX_FILENAME_ATTEMPTS {
        let log_path = trace_log_path(dir, timestamp, pid, attempt);
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        match options.open(&log_path) {
            Ok(file) => return Ok((log_path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique trace filename",
    ))
}

fn reserve_rotated_trace_file(
    current_path: &Path,
    next_rotation: &mut u32,
) -> io::Result<(PathBuf, std::fs::File)> {
    let directory = current_path
        .parent()
        .ok_or_else(|| io::Error::other("trace path has no parent directory"))?;
    let stem = current_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| io::Error::other("trace filename is not valid UTF-8"))?;

    for _ in 0..MAX_FILENAME_ATTEMPTS {
        let path = directory.join(format!("{stem}.{}.log", *next_rotation));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        match options.open(&path) {
            Ok(file) => {
                // The suffix is now taken by a real file.
                *next_rotation = next_rotation.saturating_add(1);
                return Ok((path, file));
            }
            // Something else already holds this suffix, so skip it for good.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                *next_rotation = next_rotation.saturating_add(1);
                continue;
            }
            // Nothing was created, so the suffix must stay available. Burning
            // it on a transient failure would leave a gap in the sequence once
            // the volume recovers, and a missing number reads as a deleted
            // file — which this driver never does.
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique rotated trace filename",
    ))
}

fn trace_log_path(dir: &Path, timestamp: &str, pid: u32, attempt: u32) -> PathBuf {
    let collision_suffix = if attempt == 0 {
        String::new()
    } else {
        format!("_{attempt}")
    };
    dir.join(format!(
        "{LOG_FILE_PREFIX}_{timestamp}_{pid}{collision_suffix}.log"
    ))
}

fn validate_trace_directory(dir: &Path) -> Result<(), String> {
    let temp_dir = std::env::temp_dir();
    let resolved_temp_dir = temp_dir.canonicalize().unwrap_or(temp_dir);
    if dir.starts_with(&resolved_temp_dir) {
        report(format_args!(
            "[mssql-odbc] WARNING: {ENV_TRACE_DIR} points inside the system temporary directory. Trace files may contain SQL text and parameter values."
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let metadata = dir
            .metadata()
            .map_err(|error| format!("could not inspect trace directory {dir:?}: {error}"))?;
        let mode = metadata.permissions().mode();
        if mode & 0o022 != 0 {
            report(format_args!(
                "[mssql-odbc] WARNING: {ENV_TRACE_DIR} is writable by group or other users. Ensure every user with write access is trusted: {dir:?}"
            ));
        }
    }

    Ok(())
}

fn report(args: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{args}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::remove_dir_all;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tracing_subscriber::layer::SubscriberExt;

    static NEXT_TEST_DIR: AtomicU32 = AtomicU32::new(0);

    #[derive(Clone)]
    struct TestWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for TestWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn test_directory(test_name: &str) -> PathBuf {
        let sequence = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mssqlodbc-{test_name}-{}-{sequence}",
            std::process::id()
        ));
        let _ = remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn completed_init_skips_the_shutdown_probe() {
        let once = Once::new();
        let probes = Cell::new(0);
        let installs = Cell::new(0);
        let probe = || {
            probes.set(probes.get() + 1);
            false
        };

        init_tracing_once(&once, probe, || installs.set(installs.get() + 1));
        init_tracing_once(&once, probe, || installs.set(installs.get() + 1));

        assert_eq!((probes.get(), installs.get()), (1, 1));
    }

    #[test]
    fn shutdown_probe_still_blocks_the_first_init() {
        let once = Once::new();

        init_tracing_once(&once, || true, || panic!("installed during shutdown"));

        assert!(!once.is_completed());
    }

    #[test]
    fn trace_log_path_contains_timestamp_and_pid() {
        let path = trace_log_path(Path::new("trace-dir"), "20260910123456789", 42, 0);

        assert_eq!(
            path,
            Path::new("trace-dir").join("mssql_tds_trace_20260910123456789_42.log")
        );
    }

    #[test]
    fn current_directory_is_an_explicit_trace_directory() {
        let expected = std::env::current_dir().unwrap().canonicalize().unwrap();

        let resolved = prepare_trace_directory(PathBuf::from(".")).unwrap();

        assert_eq!(resolved, expected);
    }

    #[test]
    fn relative_trace_directory_is_resolved_to_an_absolute_path() {
        let dir_name = format!(
            "mssqlodbc-relative-{}-{}",
            std::process::id(),
            NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed)
        );
        let expected = std::env::current_dir().unwrap().join(&dir_name);

        let resolved = prepare_trace_directory(PathBuf::from(&dir_name)).unwrap();

        assert!(resolved.is_absolute());
        assert_eq!(resolved, expected.canonicalize().unwrap());
        remove_dir_all(expected).unwrap();
    }

    #[test]
    fn filename_collision_adds_attempt_suffix() {
        let path = trace_log_path(Path::new("trace-dir"), "20260910123456789", 42, 3);

        assert_eq!(
            path,
            Path::new("trace-dir").join("mssql_tds_trace_20260910123456789_42_3.log")
        );
    }

    #[test]
    fn reserve_trace_file_retries_a_filename_collision() {
        let dir = test_directory("collision");
        let (first_path, first_file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let (second_path, second_file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();

        assert_eq!(
            first_path.file_name().unwrap(),
            "mssql_tds_trace_20260910123456789_42.log"
        );
        assert_eq!(
            second_path.file_name().unwrap(),
            "mssql_tds_trace_20260910123456789_42_1.log"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                first_path.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        drop((first_file, second_file));
        remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trace_file_writer_reuses_the_handle_until_closed() {
        let dir = test_directory("writer");
        let (path, file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let writer = Arc::new(TraceFileWriter::new(path.clone(), file, u64::MAX));
        let make_writer = SharedTraceFileWriter(Arc::clone(&writer));

        make_writer
            .make_writer_for_env_state(writer.state(), true)
            .write_all(b"first\n")
            .unwrap();
        make_writer
            .make_writer_for_env_state(writer.state(), true)
            .write_all(b"second\n")
            .unwrap();

        assert_eq!(writer.open_count.load(Ordering::Relaxed), 1);
        writer.close();

        let moved_path = path.with_extension("moved");
        std::fs::rename(&path, &moved_path).unwrap();
        std::fs::rename(&moved_path, &path).unwrap();

        make_writer
            .make_writer_for_env_state(writer.state(), true)
            .write_all(b"third\n")
            .unwrap();
        assert_eq!(writer.open_count.load(Ordering::Relaxed), 2);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "first\nsecond\nthird\n"
        );

        writer.close();
        remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trace_file_writer_does_not_cache_without_an_environment() {
        let dir = test_directory("transient-writer");
        let (path, file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let writer = Arc::new(TraceFileWriter::new(path.clone(), file, u64::MAX));
        writer.close();
        let make_writer = SharedTraceFileWriter(Arc::clone(&writer));

        make_writer
            .make_writer_for_env_state(writer.state(), false)
            .write_all(b"first\n")
            .unwrap();
        assert!(writer.state().file.is_none());

        remove_dir_all(dir).unwrap();
    }

    /// The no-ENV path writes through a handle reopened per event rather than
    /// the cached one, and it has to keep the same rollover accounting. The
    /// test above pins only that nothing is cached, with a `u64::MAX`
    /// threshold, so dropping `record_written` from `TraceWriter::Transient`
    /// leaves it green — and a process with no live environment would then
    /// write one unbounded file, which is the failure AB#48091 exists to
    /// remove.
    #[test]
    fn rotation_follows_the_writer_without_an_environment_too() {
        let dir = test_directory("transient-rotation");
        let (path, file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let writer = Arc::new(TraceFileWriter::new(path.clone(), file, 5));
        let make_writer = SharedTraceFileWriter(Arc::clone(&writer));
        writer.close();

        let write = |payload: &[u8]| {
            make_writer
                .make_writer_for_env_state(writer.state(), false)
                .write_all(payload)
                .unwrap();
        };
        let rotated = path.with_file_name(format!(
            "{}.1.log",
            path.file_stem().unwrap().to_string_lossy()
        ));

        write(b"first");
        assert_eq!(
            writer.state().bytes_written,
            5,
            "the no-ENV path must advance the rollover counter like the cached one"
        );

        write(b"second"); // crosses the 5-byte limit, so this event rolls over
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(&rotated).unwrap(), "second");

        // A failed reservation must leave this path writing to the current
        // file and must not consume the number, exactly as the cached path does.
        writer.state().base_path = dir.join("absent").join("mssql_tds_trace.log");
        write(b"third");
        assert_eq!(
            writer.state().next_rotation,
            2,
            "a transient failure must not burn a rollover number"
        );
        assert_eq!(std::fs::read_to_string(&rotated).unwrap(), "secondthird");

        remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trace_file_writer_recovers_a_poisoned_lock() {
        let dir = test_directory("poison");
        let (path, file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let writer = Arc::new(TraceFileWriter::new(path.clone(), file, u64::MAX));
        let make_writer = SharedTraceFileWriter(Arc::clone(&writer));
        let _ = std::panic::catch_unwind(|| {
            let _guard = writer.state.lock().unwrap();
            panic!("poison the trace serialization lock");
        });

        make_writer
            .make_writer_for_env_state(writer.state(), true)
            .write_all(b"after poison\n")
            .unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "after poison\n");
        writer.close();
        remove_dir_all(dir).unwrap();
    }

    #[test]
    fn event_writer_serializes_close_until_it_is_dropped() {
        let dir = test_directory("close-serialization");
        let (path, file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let writer = Arc::new(TraceFileWriter::new(path, file, u64::MAX));
        let make_writer = SharedTraceFileWriter(Arc::clone(&writer));
        let event_writer = make_writer.make_writer_for_env_state(writer.state(), true);

        assert!(matches!(
            writer.state.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        drop(event_writer);
        writer.close();
        assert!(writer.state().file.is_none());
        remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trace_file_writer_rotates_between_events_and_keeps_every_file() {
        let dir = test_directory("rotation");
        let (path, file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let writer = Arc::new(TraceFileWriter::new(path.clone(), file, 5));
        let make_writer = SharedTraceFileWriter(Arc::clone(&writer));
        let rotation = |index: u32| {
            path.with_file_name(format!(
                "{}.{index}.log",
                path.file_stem().unwrap().to_string_lossy()
            ))
        };

        // The 5-byte threshold is reached by each write, so the next event rolls
        // over. An event is never split across two files.
        for payload in [
            b"first".as_slice(),
            b"second".as_slice(),
            b"third".as_slice(),
        ] {
            make_writer
                .make_writer_for_env_state(writer.state(), true)
                .write_all(payload)
                .unwrap();
        }

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(rotation(1)).unwrap(), "second");
        assert_eq!(std::fs::read_to_string(rotation(2)).unwrap(), "third");

        writer.close();
        remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotation_never_removes_an_earlier_trace_file() {
        let dir = test_directory("no-deletion");
        let (path, file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let writer = Arc::new(TraceFileWriter::new(path, file, 1));
        let make_writer = SharedTraceFileWriter(Arc::clone(&writer));

        // A one-byte threshold rolls over on every event after the first.
        for _ in 0..12 {
            make_writer
                .make_writer_for_env_state(writer.state(), true)
                .write_all(b"x")
                .unwrap();
        }
        writer.close();

        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            12,
            "the driver must retain every rotated trace file"
        );
        remove_dir_all(dir).unwrap();
    }

    /// The rollover-failure arm: a full or read-only volume must not stop the
    /// driver writing, and must not re-attempt rotation on every later event.
    #[test]
    fn a_failed_rollover_keeps_writing_and_retries_once_per_limit() {
        let dir = test_directory("rotation-failure");
        let (path, file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let writer = Arc::new(TraceFileWriter::new(path.clone(), file, 8));
        let make_writer = SharedTraceFileWriter(Arc::clone(&writer));

        // Point rollover at a directory that does not exist, so reserving the
        // next file fails the way an unwritable volume would.
        writer.state().base_path = dir.join("absent").join("mssql_tds_trace.log");

        let write = |payload: &[u8]| {
            make_writer
                .make_writer_for_env_state(writer.state(), true)
                .write_all(payload)
                .unwrap();
        };

        write(b"aaaaaaaa"); // reaches the 8-byte limit
        assert_eq!(writer.state().bytes_written, 8);

        write(b"bb"); // crosses it: one failed rollover attempt, then 2 bytes
        assert_eq!(
            writer.state().bytes_written,
            2,
            "a failed rollover must still reset the counter"
        );

        write(b"cc"); // still under the limit: must not retry
        assert_eq!(
            writer.state().bytes_written,
            4,
            "rollover must be retried at most once per max_file_size, not per event"
        );

        // Reaching the limit again must produce a *second* attempt: a
        // regression that gave up permanently after the first failure would
        // otherwise pass everything above.
        write(b"dddd"); // 4 + 4 = 8; the check runs before the write, so no attempt yet
        assert_eq!(writer.state().bytes_written, 8);

        write(b"e"); // crosses again: second attempt, fails, counter resets
        assert_eq!(
            writer.state().bytes_written,
            1,
            "rotation must be attempted again once the limit is reached a second time"
        );

        // A failed create must not consume the suffix: nothing was written to
        // `.1.log`, so a later recovery has to reuse it rather than skip to
        // `.2.log` and leave a gap that reads as a deleted file.
        assert_eq!(
            writer.state().next_rotation,
            1,
            "a transient failure must not burn a rollover number"
        );

        // Writing continued in the original file and nothing new was created.
        writer.close();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "aaaaaaaabbccdddde");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        remove_dir_all(dir).unwrap();
    }

    /// Once the volume recovers, rollover must resume at the number the failed
    /// attempt did not consume, so the sequence stays contiguous.
    #[test]
    fn a_recovered_rollover_reuses_the_number_the_failure_left_free() {
        let dir = test_directory("rotation-recovery");
        let (path, file) = reserve_trace_file(&dir, "20260910123456789", 42).unwrap();
        let mut next_rotation = 1;
        let absent = dir.join("absent").join("mssql_tds_trace.log");

        // Fails: the parent directory does not exist.
        assert!(reserve_rotated_trace_file(&absent, &mut next_rotation).is_err());
        assert_eq!(next_rotation, 1, "a failed create must not take the number");

        // The same counter now yields `.1.log` against a usable directory.
        let (recovered, _handle) = reserve_rotated_trace_file(&path, &mut next_rotation).unwrap();
        assert_eq!(
            recovered.file_name().unwrap(),
            format!("{}.1.log", path.file_stem().unwrap().to_string_lossy()).as_str()
        );
        assert_eq!(next_rotation, 2);

        drop(file);
        remove_dir_all(dir).unwrap();
    }

    /// `MSSQL_TDS_TRACE_MAX_FILE_SIZE_MB` is operator-supplied, so every
    /// rejected shape must fall back to the default rather than propagate.
    ///
    /// Exercises [`bounded_value`] rather than [`bounded_env_u64`]: setting an
    /// environment variable is unsound while sibling tests may be reading one
    /// concurrently, so the validation is tested where it is pure.
    #[test]
    fn bounded_value_rejects_out_of_range_and_malformed_values() {
        const NAME: &str = "MSSQL_TDS_TRACE_MAX_FILE_SIZE_MB";
        const DEFAULT: u64 = 100;

        let bounded = |value: &str| bounded_value(NAME, value, DEFAULT, 1, 1024);

        for rejected in ["0", "1025", "abc", "", "-1", "12.5", "99999999999999999999"] {
            assert_eq!(bounded(rejected), DEFAULT, "{rejected:?} should fall back");
        }

        for (accepted, expected) in [("1", 1), ("512", 512), ("1024", 1024)] {
            assert_eq!(bounded(accepted), expected, "{accepted:?} is in range");
        }
    }

    #[test]
    fn an_unrelated_file_in_the_trace_directory_is_left_alone() {
        // Init-time behaviour is covered end-to-end in
        // `tests/e2e/tests/trace_rotation_test.cpp`, which loads the real driver.
        // Asserting it here would require installing a global tracing subscriber,
        // which would redirect every later test in this binary.
        let dir = test_directory("no-cleanup");
        let bystander = dir.join("mssql_tds_trace_from_another_process.log");
        std::fs::write(&bystander, b"keep").unwrap();

        let resolved = prepare_trace_directory(dir.clone()).unwrap();
        let (_path, file) = reserve_trace_file(&resolved, "20260910123456789", 42).unwrap();
        drop(file);

        assert_eq!(std::fs::read_to_string(&bystander).unwrap(), "keep");
        remove_dir_all(dir).unwrap();
    }

    #[test]
    fn formatter_emits_stable_fields_without_span_context() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let test_output = Arc::clone(&output);
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(move || TestWriter(Arc::clone(&test_output)))
                .event_format(LogFormatter),
        );

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                target: "mssql_tds::connection::tds_client",
                "execute",
                sql_command = "SELECT 'SECRET_SQL_LITERAL'"
            );
            let _entered = span.enter();
            tracing::info!(target: "mssqlodbc::test", operation_id = 42_u64, "completed");
        });

        let output = output.lock().unwrap();
        let output = std::str::from_utf8(&output).unwrap();
        let fields: Vec<_> = output.splitn(5, ',').collect();
        assert_eq!(fields.len(), 5);
        assert!(fields[0].contains('T'));
        assert!(fields[0].ends_with('Z'));
        assert!(fields[1].trim().parse::<u64>().is_ok());
        assert_eq!(fields[2].trim(), "INFO");
        assert_eq!(fields[3].trim(), "mssqlodbc::test");
        assert!(fields[4].contains("completed"));
        assert!(fields[4].contains("operation_id=42"));
        assert!(!output.contains("sql_command"));
        assert!(!output.contains("SECRET_SQL_LITERAL"));
    }

    #[test]
    fn each_thread_keeps_its_own_trace_thread_number() {
        let id = trace_thread_id();
        assert_eq!(trace_thread_id(), id);
        let other = std::thread::spawn(|| (trace_thread_id(), trace_thread_id()))
            .join()
            .unwrap();
        assert_eq!(other.0, other.1);
        assert_ne!(other.0, id);
    }

    fn capture_correlation(work: impl FnOnce()) -> String {
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(move || TestWriter(Arc::clone(&sink)))
                .event_format(LogFormatter),
        );
        mssql_tds::trace_context::enable();
        tracing::subscriber::with_default(subscriber, work);
        String::from_utf8(output.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn new_disconnected_connect_validation_clears_the_previous_attempt_guid() {
        use crate::api::odbc_types::{
            SQL_DRIVER_PROMPT, SQL_ERROR, SQL_HANDLE_DBC, SQL_NTS, SQL_SUCCESS,
        };
        use crate::api::{SQLDriverConnectW, SQLGetDiagRecW};
        use crate::handles::dbc::ConnectionState;
        use crate::handles::{DbcHandle, handle_from_raw};
        use crate::test_support::TestHandles;
        use mssql_tds::trace_context;

        for state in [
            ConnectionState::Disconnected,
            ConnectionState::Connecting,
            ConnectionState::Connected,
        ] {
            let id = uuid::Uuid::new_v4();
            let expected = if state == ConnectionState::Disconnected {
                None
            } else {
                Some(id)
            };
            let output = capture_correlation(|| {
                let h = TestHandles::with_env_dbc();
                let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
                dbc.trace.begin_attempt(id);
                dbc.inner.lock().unwrap().connection_state = state;
                assert_eq!(
                    unsafe {
                        SQLDriverConnectW(
                            h.dbc,
                            std::ptr::null_mut(),
                            std::ptr::null(),
                            SQL_NTS,
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null_mut(),
                            SQL_DRIVER_PROMPT,
                        )
                    },
                    SQL_ERROR
                );
                assert_eq!(dbc.inner.lock().unwrap().connection_state, state);
                let mut sqlstate = [0_u16; 6];
                assert_eq!(
                    unsafe {
                        SQLGetDiagRecW(
                            SQL_HANDLE_DBC,
                            h.dbc,
                            1,
                            sqlstate.as_mut_ptr(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null_mut(),
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!(String::from_utf16(&sqlstate[..5]).unwrap(), "HY110");
                let _scope = unsafe { context_for(h.dbc, "SQLGetDiagRecW") }.enter();
                assert_eq!(trace_context::snapshot().cid, expected);
            });
            let cid = expected.map_or_else(
                || "cid=- ".to_string(),
                |id| format!("cid={} ", id.to_string().to_uppercase()),
            );
            let lines: Vec<_> = output
                .lines()
                .filter(|line| line.contains("SQLGetDiagRecW"))
                .collect();
            assert!(!lines.is_empty());
            assert!(lines.iter().all(|line| line.contains(&cid)));
        }
    }

    #[test]
    fn descriptor_reads_correlate_to_the_owning_connection_not_the_ambient_statement() {
        use crate::api::SQLGetDescFieldW;
        use crate::api::odbc_types::{SQL_DESC_COUNT, SQL_SUCCESS, SqlSmallInt};
        use crate::handles::{DbcHandle, handle_from_raw};
        use crate::test_support::TestHandles;
        use mssql_tds::trace_context::{self, Snapshot};

        trace_context::enable();
        let mut h = TestHandles::with_env_dbc_stmt();
        let explicit = h.alloc_explicit_desc();
        let mut other = TestHandles::with_env_dbc();
        let other_descriptor = other.alloc_explicit_desc();
        for handle in [h.dbc, other.dbc] {
            let dbc = unsafe { handle_from_raw::<DbcHandle>(handle) };
            dbc.trace.establish(uuid::Uuid::new_v4());
        }

        for (descriptor, owner) in [
            (h.ard(), h.dbc),
            (h.apd(), h.dbc),
            (h.ird(), h.dbc),
            (h.ipd(), h.dbc),
            (explicit, h.dbc),
            (other_descriptor, other.dbc),
        ] {
            let expected = {
                let _owner = unsafe { context_for(owner, "SQLGetConnectAttrW") }.enter();
                trace_context::snapshot()
            };
            assert!(expected.dbc.is_some());
            assert!(expected.cid.is_some());
            assert_eq!(expected.stmt, None);
            assert_eq!(expected.exec, None);

            let output = capture_correlation(|| {
                let _ambient = unsafe { context_for(h.stmt, "SQLExecute") }.enter();
                let ambient = trace_context::snapshot();
                assert!(ambient.stmt.is_some());
                assert!(ambient.exec.is_some());
                {
                    let _descriptor =
                        unsafe { context_for(descriptor, "SQLGetDescFieldW") }.enter();
                    assert_eq!(trace_context::snapshot(), expected);
                }
                let mut count: SqlSmallInt = -1;
                assert_eq!(
                    unsafe {
                        SQLGetDescFieldW(
                            descriptor,
                            0,
                            SqlSmallInt::try_from(SQL_DESC_COUNT).unwrap(),
                            (&mut count as *mut SqlSmallInt).cast(),
                            0,
                            std::ptr::null_mut(),
                        )
                    },
                    SQL_SUCCESS
                );
                assert_eq!(count, 0);
                assert_eq!(trace_context::snapshot(), ambient);
            });
            let lines: Vec<_> = output.lines().collect();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("SQLGetDescFieldW called"))
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("SQLGetDescFieldW returning"))
            );
            for line in lines {
                assert!(line.contains(&format!("dbc={} ", expected.dbc.unwrap())));
                assert!(line.contains(&format!(
                    "cid={} ",
                    expected.cid.unwrap().to_string().to_uppercase()
                )));
                assert!(!line.contains("stmt="));
                assert!(!line.contains("exec="));
            }
            assert_eq!(trace_context::snapshot(), Snapshot::default());
        }
    }

    #[test]
    fn describe_parameter_rpcs_start_executions_but_cached_reads_do_not_activate_them() {
        use crate::api::SQLDescribeParam;
        use crate::api::odbc_types::{SQL_ERROR, SQL_INTEGER, SQL_NULLABLE, SQL_SUCCESS};
        use crate::handles::stmt::{ParameterDescription, PreparedPlan};
        use crate::handles::{DbcHandle, StmtHandle, handle_from_raw};
        use crate::test_support::TestHandles;
        use mssql_tds::connection::tds_client::PreparedStatement;
        use mssql_tds::test_client_support::{done_no_more, sql_error, tds_client_from_tokens};

        let id = uuid::Uuid::new_v4();
        let output = capture_correlation(|| {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            dbc.trace.establish(id);
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            stmt.inner.lock().unwrap().prepared = Some(PreparedPlan {
                escape_translation: None,
                stmt: PreparedStatement::new("SELECT @P1".to_string()),
                marker_count: 1,
                original_sql: "SELECT ?".to_string(),
            });
            let describe = |parameter| unsafe {
                SQLDescribeParam(
                    h.stmt,
                    parameter,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            for execution in 1..=2 {
                dbc.inner
                    .lock()
                    .unwrap()
                    .wire
                    .put_client_for_test(tds_client_from_tokens(vec![
                        sql_error(11529, 16, "no metadata could be determined"),
                        done_no_more(),
                    ]));
                assert_eq!(describe(1), SQL_ERROR);
                let _scope = unsafe { context_for(h.stmt, "SQLRowCount") }.enter();
                assert_eq!(mssql_tds::trace_context::snapshot().exec, Some(execution));
            }
            stmt.inner
                .lock()
                .unwrap()
                .parameter_metadata
                .push(ParameterDescription {
                    data_type: SQL_INTEGER,
                    parameter_size: 10,
                    decimal_digits: 0,
                    nullable: SQL_NULLABLE,
                });
            assert_eq!(describe(1), SQL_SUCCESS);
            assert_eq!(describe(0), SQL_ERROR);
            let _scope = unsafe { context_for(h.stmt, "SQLRowCount") }.enter();
            assert_eq!(mssql_tds::trace_context::snapshot().exec, Some(2));
        });
        let cid = format!("cid={} ", id.to_string().to_uppercase());
        for execution in 1..=2 {
            let execution = format!("exec={execution} ");
            let lines: Vec<_> = output
                .lines()
                .filter(|line| line.contains(&execution))
                .collect();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("SQLDescribeParam called"))
            );
            assert!(lines.iter().any(|line| line.contains(", mssql_tds::")));
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("SQLDescribeParam: metadata RPC failed"))
            );
            assert!(
                lines.iter().any(|line| line.contains(", DEBUG, ")
                    && line.contains("SQLDescribeParam returning"))
            );
            assert!(
                lines
                    .iter()
                    .all(|line| line.contains(&cid) && line.contains("stmt="))
            );
        }
    }

    #[test]
    fn cross_thread_cancel_keeps_the_interrupted_execution_correlation() {
        use crate::api::odbc_types::{SQL_ERROR, SQL_NTS, SQL_SUCCESS, SqlHandle};
        use crate::api::{SQLCancel, SQLExecDirectW};
        use crate::handles::{DbcHandle, StmtHandle, handle_from_raw};
        use crate::test_support::{TestHandles, connect_mock_server};
        use mssql_mock_tds::QueryResponse;
        use std::time::{Duration, Instant};

        let id = uuid::Uuid::new_v4();
        let output = capture_correlation(|| {
            let h = TestHandles::with_env_dbc_stmt();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            let _server = connect_mock_server(
                dbc,
                "SELECT 1",
                QueryResponse::select_one().with_delay(Duration::from_secs(8)),
            );
            dbc.trace.establish(id);
            dbc.set_connection_timeout(1);
            let raw = h.stmt as usize;
            let dispatch = tracing::dispatcher::get_default(Clone::clone);
            std::thread::scope(|scope| {
                let worker = scope.spawn(move || {
                    tracing::dispatcher::with_default(&dispatch, || {
                        let sql: Vec<u16> = "SELECT 1".encode_utf16().chain([0]).collect();
                        unsafe { SQLExecDirectW(raw as SqlHandle, sql.as_ptr(), SQL_NTS.into()) }
                    })
                });
                let deadline = Instant::now() + Duration::from_secs(2);
                while dbc.inner.lock().unwrap().wire.client().is_some() && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(dbc.inner.lock().unwrap().wire.client().is_none());
                assert_eq!(unsafe { SQLCancel(h.stmt) }, SQL_SUCCESS);
                assert_eq!(worker.join().unwrap(), SQL_ERROR);
            });
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            assert_eq!(
                stmt.inner.lock().unwrap().diag_records[0].sql_state,
                *b"HY008"
            );
            assert_eq!(mssql_tds::trace_context::snapshot(), Default::default());
        });
        for api in ["SQLExecDirectW", "SQLCancel"] {
            let lines: Vec<_> = output.lines().filter(|line| line.contains(api)).collect();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains(&format!("{api} called")))
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains(&format!("{api} returning")))
            );
            for line in lines {
                assert!(line.contains(&format!("cid={} ", id.to_string().to_uppercase())));
                assert!(line.contains("stmt="));
                if line.contains("SQLCancel called") {
                    assert!(!line.contains("exec="));
                } else {
                    assert!(line.contains("exec=1 "));
                }
            }
        }
    }

    #[test]
    fn cancel_before_token_publication_targets_the_reserved_execution() {
        use crate::api::SQLCancel;
        use crate::api::odbc_types::{SQL_SUCCESS, SqlHandle};
        use crate::handles::{DbcHandle, StmtHandle, handle_from_raw};
        use crate::test_support::TestHandles;
        use mssql_tds::connection::tds_client::ExecuteOptions;
        use mssql_tds::error::Error as TdsError;
        use mssql_tds::test_client_support::{done_no_more, tds_client_from_tokens};
        use mssql_tds::trace_context;
        use std::time::{Duration, Instant};

        for previous_execution in [false, true] {
            let id = uuid::Uuid::new_v4();
            let expected_execution = if previous_execution { 2 } else { 1 };
            let output = capture_correlation(|| {
                let h = TestHandles::with_env_dbc_stmt();
                let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
                let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
                dbc.trace.establish(id);
                if previous_execution {
                    let _previous = unsafe { context_for(h.stmt, "SQLExecute") }.enter();
                    trace_context::activate_execution();
                }

                let _execution = unsafe { context_for(h.stmt, "SQLExecute") }.enter();
                let operation = stmt.begin_operation().unwrap();
                assert_eq!(trace_context::snapshot().exec, Some(expected_execution));
                let raw = h.stmt as usize;
                let dispatch = tracing::dispatcher::get_default(Clone::clone);
                std::thread::scope(|scope| {
                    let (done, completed) = std::sync::mpsc::channel();
                    let cancel = scope.spawn(move || {
                        tracing::dispatcher::with_default(&dispatch, || {
                            let rc = unsafe { SQLCancel(raw as SqlHandle) };
                            assert_eq!(trace_context::snapshot(), Default::default());
                            done.send(rc).unwrap();
                        });
                    });
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !stmt.cancellation_state_for_test().1 {
                        assert!(Instant::now() < deadline, "SQLCancel never signalled");
                        std::thread::yield_now();
                    }
                    let token = stmt.new_execution_cancel().unwrap();
                    let mut client = tds_client_from_tokens(vec![done_no_more()]);
                    let result = dbc.runtime.block_on(
                        client
                            .execute("SELECT 1".to_string(), ExecuteOptions::new().cancel(&token)),
                    );
                    assert!(matches!(result, Err(TdsError::OperationCancelledError(_))));
                    // No accepted execution has been published yet.
                    {
                        let _continuation = unsafe { context_for(h.stmt, "SQLRowCount") }.enter();
                        assert_eq!(
                            trace_context::snapshot().exec,
                            previous_execution.then_some(1)
                        );
                    }
                    trace_context::activate_execution();
                    assert!(completed.try_recv().is_err());
                    drop(operation);
                    assert_eq!(
                        completed.recv_timeout(Duration::from_secs(2)).unwrap(),
                        SQL_SUCCESS
                    );
                    cancel.join().unwrap();
                });
                assert_eq!(trace_context::snapshot().exec, Some(expected_execution));
            });
            let lines: Vec<_> = output
                .lines()
                .filter(|line| line.contains("SQLCancel"))
                .collect();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("SQLCancel: target settled"))
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("SQLCancel returning"))
            );
            for line in lines {
                assert!(line.contains(&format!("cid={} ", id.to_string().to_uppercase())));
                assert!(line.contains("stmt="));
                if line.contains("SQLCancel called") {
                    assert!(!line.contains("exec="));
                } else {
                    assert!(
                        line.contains(&format!("exec={expected_execution} ")),
                        "{line}"
                    );
                }
            }
        }
    }

    #[test]
    fn exported_execution_and_tds_events_share_correlation() {
        assert_exported_execution_correlation(false);
    }

    #[test]
    fn exported_prepared_execution_and_continuations_share_correlation() {
        assert_exported_execution_correlation(true);
    }

    fn assert_exported_execution_correlation(prepared: bool) {
        use crate::api::odbc_types::{
            SQL_C_LONG, SQL_ERROR, SQL_INTEGER, SQL_NTS, SQL_PARAM_INPUT, SQL_SUCCESS,
        };
        use crate::api::{
            SQLBindParameter, SQLExecDirectW, SQLExecute, SQLNumResultCols, SQLPrepareW,
            SQLRowCount, SQLSetStmtAttrW,
        };
        use crate::handles::{DbcHandle, StmtHandle, handle_from_raw};
        use crate::test_support::TestHandles;
        use mssql_tds::datatypes::column_values::ColumnValues;
        use mssql_tds::query::result::ReturnValue;
        use mssql_tds::test_client_support::{
            done_no_more, done_proc_no_more, int_columns, return_value, tds_client_from_tokens,
        };
        use mssql_tds::token::tokenitems::ReturnValueStatus;

        let id = uuid::Uuid::new_v4();
        let api = if prepared {
            "SQLExecute"
        } else {
            "SQLExecDirectW"
        };
        let output = capture_correlation(|| {
            let h = TestHandles::with_env_dbc_stmt();
            h.mark_dbc_connected();
            let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
            dbc.trace.establish(id);
            let sql: Vec<u16> = "SELECT 1".encode_utf16().chain([0]).collect();
            let mut responses = Vec::new();
            if prepared {
                assert_eq!(
                    unsafe { SQLPrepareW(h.stmt, sql.as_ptr(), SQL_NTS.into()) },
                    SQL_SUCCESS
                );
                responses.push(return_value(ReturnValue {
                    param_ordinal: 0,
                    param_name: "@handle".to_string(),
                    value: ColumnValues::Int(27),
                    column_metadata: Box::new(int_columns(1).remove(0)),
                    status: ReturnValueStatus::OutputParam,
                }));
            }
            responses.extend(if prepared {
                [done_proc_no_more(), done_proc_no_more()]
            } else {
                [done_no_more(), done_no_more()]
            });
            dbc.inner
                .lock()
                .unwrap()
                .wire
                .put_client_for_test(tds_client_from_tokens(responses));
            for execution in 1..=2 {
                assert_eq!(
                    unsafe {
                        if prepared {
                            SQLExecute(h.stmt)
                        } else {
                            SQLExecDirectW(h.stmt, sql.as_ptr(), SQL_NTS.into())
                        }
                    },
                    SQL_SUCCESS
                );
                let mut rows = 0;
                assert_eq!(unsafe { SQLRowCount(h.stmt, &mut rows) }, SQL_SUCCESS);
                let context = unsafe { context_for(h.stmt, "SQLRowCount") };
                let _scope = context.enter();
                assert_eq!(mssql_tds::trace_context::snapshot().exec, Some(execution));
            }
            let stmt = unsafe { handle_from_raw::<StmtHandle>(h.stmt) };
            assert!(stmt.trace.is_some());
            assert_eq!(mssql_tds::trace_context::snapshot(), Default::default());
            let _diagnostic = unsafe { context_for(h.stmt, "SQLGetDiagRecW") }.enter();
            let snapshot = mssql_tds::trace_context::snapshot();
            assert_eq!(snapshot.cid, Some(id));
            assert!(snapshot.stmt.is_some());
            assert_eq!(snapshot.exec, None);
            drop(_diagnostic);

            let invalid: Vec<u16> = "{call}".encode_utf16().chain([0]).collect();
            assert_eq!(
                unsafe { SQLPrepareW(h.stmt, invalid.as_ptr(), SQL_NTS.into()) },
                SQL_ERROR
            );
            let mut columns = -1;
            assert_eq!(
                unsafe { SQLNumResultCols(h.stmt, &mut columns) },
                SQL_SUCCESS
            );
            assert_eq!(columns, 0);
            {
                let _scope = unsafe { context_for(h.stmt, "SQLNumResultCols") }.enter();
                assert_eq!(mssql_tds::trace_context::snapshot().exec, Some(2));
            }

            let next: Vec<u16> = "SELECT ?".encode_utf16().chain([0]).collect();
            assert_eq!(
                unsafe { SQLPrepareW(h.stmt, next.as_ptr(), SQL_NTS.into()) },
                SQL_SUCCESS
            );
            for api in ["SQLNumResultCols", "SQLDescribeColW", "SQLColAttributeW"] {
                let _scope = unsafe { context_for(h.stmt, api) }.enter();
                let snapshot = mssql_tds::trace_context::snapshot();
                assert_eq!(snapshot.cid, Some(id));
                assert!(snapshot.stmt.is_some());
                assert_eq!(snapshot.exec, None);
            }
            let metadata = capture_correlation(|| {
                assert_eq!(unsafe { SQLNumResultCols(h.stmt, &mut columns) }, SQL_ERROR);
                let state = stmt.inner.lock().unwrap();
                assert_eq!(state.diag_records[0].sql_state, *b"HY010");
            });
            let lines: Vec<_> = metadata.lines().collect();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("SQLNumResultCols called"))
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains("SQLNumResultCols returning"))
            );
            assert!(lines.iter().all(|line| {
                line.contains(&format!("cid={} ", id.to_string().to_uppercase()))
                    && line.contains("stmt=")
                    && !line.contains("exec=")
            }));
            let mut value = 7_i32;
            assert_eq!(
                unsafe {
                    SQLBindParameter(
                        h.stmt,
                        1,
                        SQL_PARAM_INPUT,
                        SQL_C_LONG,
                        SQL_INTEGER,
                        10,
                        0,
                        (&mut value as *mut i32).cast(),
                        0,
                        std::ptr::null_mut(),
                    )
                },
                SQL_SUCCESS
            );
            assert_eq!(
                unsafe { SQLSetStmtAttrW(h.stmt, -999, std::ptr::null_mut(), 0) },
                SQL_ERROR
            );
        });
        let expected_id = format!("cid={} ", id.to_string().to_uppercase());
        for api in ["SQLPrepareW", "SQLBindParameter", "SQLSetStmtAttrW"] {
            let lines: Vec<_> = output.lines().filter(|line| line.contains(api)).collect();
            assert!(!lines.is_empty());
            assert!(lines.iter().all(|line| {
                line.contains(&expected_id) && line.contains("stmt=") && !line.contains("exec=")
            }));
        }
        for execution in 1..=2 {
            let execution = format!("exec={execution} ");
            let lines: Vec<_> = output
                .lines()
                .filter(|line| line.contains(&execution))
                .collect();
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains(&format!("{api} called")))
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.contains(&format!("{api} returning")))
            );
            assert!(lines.iter().any(|line| line.contains("SQLRowCount called")));
            assert!(lines.iter().any(|line| line.contains(", mssql_tds::")));
            assert!(
                lines
                    .iter()
                    .all(|line| line.contains(&expected_id) && line.contains("stmt="))
            );
        }
    }

    #[test]
    fn panic_free_and_invalid_handle_logs_keep_safe_context() {
        use crate::api::odbc_types::SQL_ERROR;
        use crate::test_support::TestHandles;

        let id = uuid::Uuid::new_v4();
        let output = capture_correlation(|| {
            let mut h = TestHandles::with_env_dbc_stmt();
            let dbc =
                unsafe { crate::handles::handle_from_raw::<crate::handles::DbcHandle>(h.dbc) };
            dbc.trace.establish(id);
            let ret = crate::ffi_entry!(
                "CorrelationPanic",
                h.stmt,
                tracing::debug!("panic entry"),
                panic!("test panic")
            );
            assert_eq!(ret, SQL_ERROR);
            assert_eq!(mssql_tds::trace_context::snapshot(), Default::default());
            let extra = h.alloc_extra_stmt();
            h.free_extra_stmt(extra);
            let _invalid = unsafe { context_for(extra, "SQLFreeHandle") }.enter();
            assert_eq!(mssql_tds::trace_context::snapshot(), Default::default());
        });
        for marker in [
            "CorrelationPanic: panic caught",
            "CorrelationPanic returning",
            "Handle freed",
        ] {
            assert!(output.lines().any(|line| line.contains(marker)
                && line.contains(&format!("cid={} ", id.to_string().to_uppercase()))));
        }
    }

    /// A sink that panics while logging a call's return must not change the
    /// call's result, on the call whose `init_tracing` enables tracing as well
    /// as on later traced calls. The first leg needs tracing disabled at entry,
    /// so each body kind runs in a fresh child process.
    #[test]
    fn a_panicking_trace_sink_keeps_the_entry_point_result() {
        use crate::api::odbc_types::{SQL_ERROR, SQL_SUCCESS};
        use crate::test_support::TestHandles;

        const CHILD: &str = "MSSQLODBC_SINK_PANIC_BODY";
        const TEST_NAME: &str =
            "tracing_init::tests::a_panicking_trace_sink_keeps_the_entry_point_result";
        let Some(body) = std::env::var_os(CHILD) else {
            for body in ["success", "panic"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST_NAME])
                    .env(CHILD, body)
                    .env_remove(ENV_TRACE)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{body}: {:?}\n{}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let panics = body == "panic";
        let expected = if panics { SQL_ERROR } else { SQL_SUCCESS };

        struct ReturnPanicWriter;

        // The fmt layer keeps a failed event in its buffer, so only the
        // newest line identifies the event being written.
        impl Write for ReturnPanicWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let text = String::from_utf8_lossy(buf);
                assert!(
                    !text
                        .lines()
                        .next_back()
                        .unwrap_or_default()
                        .contains("returning")
                );
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let h = TestHandles::with_env_dbc();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(|| ReturnPanicWriter)
                .event_format(LogFormatter),
        );
        tracing::subscriber::with_default(subscriber, || {
            assert!(!mssql_tds::trace_context::enabled());
            let first = crate::ffi_entry!("SinkPanic", h.dbc, tracing::debug!("sink entry"), {
                mssql_tds::trace_context::enable();
                if panics {
                    panic!("body failed");
                }
                SQL_SUCCESS
            });
            assert_eq!(first, expected);
            let traced = crate::ffi_entry!("SinkPanic", h.dbc, tracing::debug!("sink entry"), {
                if panics {
                    panic!("body failed");
                }
                SQL_SUCCESS
            });
            assert_eq!(traced, expected);
            assert_eq!(mssql_tds::trace_context::snapshot(), Default::default());
        });
    }

    struct LateHook(Option<Box<dyn FnOnce()>>);

    impl Drop for LateHook {
        fn drop(&mut self) {
            if let Some(hook) = self.0.take() {
                hook();
            }
        }
    }

    thread_local! {
        static LATE_HOOK: std::cell::RefCell<LateHook> =
            const { std::cell::RefCell::new(LateHook(None)) };
    }

    /// A step a thread takes before or after it registers [`LATE_HOOK`].
    #[derive(Clone, Copy, Debug)]
    enum Step {
        /// Creates and closes a span on the thread.
        Create,
        /// Enters and exits a span created on another thread.
        Enter,
        /// Drops one of two handles to a span created on another thread.
        Release,
        /// Drops the last handle to a span created on another thread.
        Close,
        /// Makes a traced driver call that logs an event.
        Event,
    }

    /// Runs `before`, registers a thread-local whose destructor calls the
    /// driver, then runs `after`. Destructors run in reverse registration
    /// order, so the late calls run after every thread-local first registered
    /// by `after` is destroyed and before any registered by `before` is. Returns
    /// whether the late calls kept their results.
    fn call_driver_during_thread_teardown(
        dbc: usize,
        before: &'static [Step],
        after: &'static [Step],
        traces: bool,
    ) -> bool {
        use crate::api::odbc_types::{SQL_ERROR, SQL_SUCCESS, SqlHandle};

        let span = std::panic::AssertUnwindSafe(tracing::info_span!("stored_span"));
        let closing = tracing::info_span!("closing_span");
        let (sender, receiver) = std::sync::mpsc::channel();
        // An unused `closing` comes back so its close does not register state
        // on the thread after the hook.
        let unused = std::thread::spawn(move || {
            let dbc = dbc as SqlHandle;
            let mut closing = Some(closing);
            let mut run = |steps: &[Step]| {
                for step in steps {
                    match step {
                        Step::Create => drop(tracing::info_span!("worker_span")),
                        Step::Enter => drop(span.enter()),
                        Step::Release => drop(tracing::Span::clone(&span)),
                        Step::Close => drop(closing.take()),
                        Step::Event => assert_eq!(
                            crate::ffi_entry!(
                                "LiveCall",
                                dbc,
                                tracing::debug!("live entry"),
                                SQL_SUCCESS
                            ),
                            SQL_SUCCESS
                        ),
                    }
                }
            };
            run(before);
            LATE_HOOK.with(|_| ());
            run(after);
            LATE_HOOK.with(|hook| {
                hook.borrow_mut().0 = Some(Box::new(move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        assert_eq!(thread_can_trace(), traces);
                        let late =
                            crate::ffi_entry!("LateCall", dbc, tracing::warn!("late entry"), {
                                let _entered = span.enter();
                                let _late_span = tracing::info_span!("late_span").entered();
                                tracing::error!("late body");
                                SQL_SUCCESS
                            });
                        assert_eq!(late, SQL_SUCCESS);
                        assert_eq!(
                            crate::ffi_entry!(
                                "LatePanic",
                                dbc,
                                tracing::debug!("panicking entry"),
                                panic!("late panic")
                            ),
                            SQL_ERROR
                        );
                        drop(span);
                    }));
                    let _ = sender.send(outcome.is_ok());
                }));
            });
            closing
        })
        .join()
        .unwrap();
        drop(unused);
        receiver.recv().unwrap()
    }

    /// AB#50473: a driver call from a thread-local destructor keeps its result
    /// wherever it falls among the subscriber's own thread-local destructors.
    /// After the first case, each leaves a single sentinel to catch the
    /// destroyed locals, or none when they are all still alive and the call is
    /// traced. Only the global dispatcher survives thread teardown, so each
    /// filter runs in a child process; the span directive makes the filter keep
    /// a per-thread span scope.
    #[test]
    fn driver_calls_during_thread_teardown_keep_their_result() {
        use crate::test_support::TestHandles;
        use Step::{Close, Create, Enter, Event, Release};

        const CHILD: &str = "MSSQLODBC_TEARDOWN_CALL_FILTER";
        const TEST_NAME: &str =
            "tracing_init::tests::driver_calls_during_thread_teardown_keep_their_result";
        let Some(filter) = std::env::var_os(CHILD) else {
            for filter in ["trace", "trace,[stored_span]=trace"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST_NAME])
                    .env(CHILD, filter)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{filter}: {:?}\n{}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };

        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        install_subscriber(EnvFilter::new(filter.to_str().unwrap()), move || {
            TestWriter(Arc::clone(&sink))
        })
        .unwrap();
        mssql_tds::trace_context::enable();
        let h = TestHandles::with_env_dbc();
        let cases: [(&[Step], &[Step], bool); 6] = [
            (&[], &[Create, Enter, Event], false),
            (&[], &[Enter], false),
            (&[Enter, Release], &[Create], false),
            (&[], &[Close], false),
            (&[Create, Enter], &[Event], false),
            (&[Create], &[Enter], true),
        ];
        for (before, after, traces) in cases {
            assert!(
                call_driver_during_thread_teardown(h.dbc as usize, before, after, traces),
                "{before:?} / {after:?}"
            );
        }
        drop(h);
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let count = |marker: &str| output.lines().filter(|line| line.contains(marker)).count();
        assert_eq!(count("live entry"), 2, "{output}");
        for late in ["late entry", "late body", "LatePanic: panic caught"] {
            assert_eq!(count(late), 1, "{late}: {output}");
        }
    }

    /// A span entered on a thread and held by a thread-local that is destroyed
    /// during thread teardown must still leave the subscriber's span stacks.
    /// The filter's per-thread span scope is not freed with the thread but
    /// handed to the next thread that reuses its id, where a scope left behind
    /// would enable events the filter excludes. Where the holder registers,
    /// relative to the sentinels, sets which of them it outlives, so each
    /// position runs in a child process and checks its place in the order.
    #[test]
    fn a_span_held_past_thread_teardown_leaves_no_span_scope() {
        const CHILD: &str = "MSSQLODBC_HELD_SPAN_CHILD";
        const TEST_NAME: &str =
            "tracing_init::tests::a_span_held_past_thread_teardown_leaves_no_span_scope";
        const REGISTRY_ALIVE: u8 = 1;
        const SPAN_ALIVE: u8 = 2;
        const EVENT_ALIVE: u8 = 4;
        static HOLDER_SAW: AtomicU32 = AtomicU32::new(u32::MAX);
        let Some(position) = std::env::var_os(CHILD) else {
            for position in ["first", "after_registry", "after_span"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST_NAME])
                    .env(CHILD, position)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{position}: {:?}\n{}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let position = position.into_string().unwrap();
        let expected_alive = match position.as_str() {
            "first" => 0,
            "after_registry" => REGISTRY_ALIVE,
            "after_span" => REGISTRY_ALIVE | SPAN_ALIVE,
            other => panic!("unknown holder position {other}"),
        };

        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        install_subscriber(EnvFilter::new("warn,[stored_span]=trace"), move || {
            TestWriter(Arc::clone(&sink))
        })
        .unwrap();
        std::thread::spawn(move || {
            let register_holder = || LATE_HOOK.with(|_| ());
            match position.as_str() {
                "first" => register_holder(),
                "after_registry" => {
                    arm_registry_sentinel();
                    register_holder();
                }
                _ => {}
            }
            let entered = tracing::info_span!("stored_span").entered();
            if position == "after_span" {
                register_holder();
            }
            tracing::trace!("inside the stored span");
            LATE_HOOK.with(|hook| {
                hook.borrow_mut().0 = Some(Box::new(move || {
                    fn alive<T>(key: &'static std::thread::LocalKey<T>, bit: u8) -> u8 {
                        if key.try_with(|_| ()).is_ok() { bit } else { 0 }
                    }
                    let saw = alive(&REGISTRY_SENTINEL, REGISTRY_ALIVE)
                        | alive(&SPAN_SENTINEL, SPAN_ALIVE)
                        | alive(&EVENT_SENTINEL, EVENT_ALIVE);
                    HOLDER_SAW.store(u32::from(saw), Ordering::SeqCst);
                    drop(entered);
                }))
            });
        })
        .join()
        .unwrap();
        std::thread::spawn(|| tracing::trace!("outside the stored span"))
            .join()
            .unwrap();
        assert_eq!(
            HOLDER_SAW.load(Ordering::SeqCst),
            u32::from(expected_alive),
            "sentinels alive when the holder was destroyed"
        );
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(output.contains("inside the stored span"), "{output}");
        assert!(!output.contains("outside the stored span"), "{output}");
    }

    #[test]
    fn the_registry_sentinel_records_only_spans_still_entered() {
        let recorded = || REGISTRY_SENTINEL.with(|sentinel| sentinel.0.borrow().len());
        let gate = ThreadTeardownGate(tracing_subscriber::registry());
        tracing::subscriber::with_default(gate, || {
            let outer = tracing::info_span!("outer");
            for _ in 0..3 {
                let _outer = outer.enter();
                let _inner = tracing::info_span!("inner").entered();
                assert_eq!(recorded(), 2);
            }
            assert_eq!(recorded(), 0);
        });
    }

    #[cfg(unix)]
    static KEY_CALL_OUTCOME: Mutex<Option<(bool, crate::api::odbc_types::SqlReturn)>> =
        Mutex::new(None);

    #[cfg(unix)]
    static KEY_CALL_KEY: std::sync::OnceLock<libc::pthread_key_t> = std::sync::OnceLock::new();

    #[cfg(unix)]
    static KEY_CALL_DEFERRED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    #[cfg(unix)]
    extern "C" fn call_driver_from_key_destructor(dbc: *mut std::ffi::c_void) {
        let handle_destroyed = std::panic::catch_unwind(|| {
            let _ = std::thread::current();
        })
        .is_err();
        // Key destructors run in key order, and std's cleanup key can have the
        // higher index; setting the value again defers to the next round.
        if !handle_destroyed && !KEY_CALL_DEFERRED.swap(true, Ordering::SeqCst) {
            unsafe { libc::pthread_setspecific(*KEY_CALL_KEY.get().unwrap(), dbc) };
            return;
        }
        let rc = crate::ffi_entry!("KeyCall", dbc, tracing::debug!("key entry"), {
            tracing::error!("key body");
            crate::api::odbc_types::SQL_SUCCESS
        });
        *KEY_CALL_OUTCOME.lock().unwrap() = Some((handle_destroyed, rc));
    }

    /// AB#50473: a host callback can run after std has destroyed the thread's
    /// handle: a pthread-key destructor that runs after std's thread-cleanup
    /// key, or an `atexit` handler on macOS, whose `exit` destroys the thread's
    /// thread-locals first. On a thread that never traced no sentinel has fired,
    /// so the call is traced, and formatting it must not need that handle. Only
    /// the global dispatcher survives thread teardown, so this runs in a child
    /// process.
    #[cfg(unix)]
    #[test]
    fn a_driver_call_after_the_thread_handle_is_destroyed_keeps_its_result() {
        use crate::api::odbc_types::SQL_SUCCESS;
        use crate::test_support::TestHandles;

        const CHILD: &str = "MSSQLODBC_KEY_DESTRUCTOR_CHILD";
        const TEST_NAME: &str = "tracing_init::tests::a_driver_call_after_the_thread_handle_is_destroyed_keeps_its_result";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{:?}\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        install_subscriber(EnvFilter::new("debug"), move || {
            TestWriter(Arc::clone(&sink))
        })
        .unwrap();
        mssql_tds::trace_context::enable();
        let h = TestHandles::with_env_dbc();
        let dbc = h.dbc as usize;
        let mut key = 0;
        assert_eq!(
            unsafe { libc::pthread_key_create(&mut key, Some(call_driver_from_key_destructor)) },
            0
        );
        KEY_CALL_KEY.set(key).unwrap();
        std::thread::spawn(move || {
            let _ = std::thread::current();
            assert_eq!(
                unsafe { libc::pthread_setspecific(key, dbc as *const std::ffi::c_void) },
                0
            );
        })
        .join()
        .unwrap();
        let (handle_destroyed, rc) = KEY_CALL_OUTCOME.lock().unwrap().take().unwrap();
        drop(h);
        if cfg!(target_os = "linux") {
            assert!(handle_destroyed, "std's thread handle was still alive");
        }
        assert_eq!(rc, SQL_SUCCESS);
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        for event in ["key entry", "key body"] {
            assert!(output.contains(event), "{event}: {output}");
        }
    }

    #[cfg(unix)]
    static EXIT_ENV: std::sync::atomic::AtomicPtr<std::ffi::c_void> =
        std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

    #[cfg(unix)]
    static EXIT_DBC: std::sync::atomic::AtomicPtr<std::ffi::c_void> =
        std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

    #[cfg(unix)]
    static EXIT_STMT: std::sync::atomic::AtomicPtr<std::ffi::c_void> =
        std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

    #[cfg(unix)]
    thread_local! {
        static EXIT_PROBE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Runs where a host's C++ static destructor runs: `exit` destroys the
    /// exiting thread's thread-locals first, then calls the `atexit` /
    /// `__cxa_atexit` handlers (glibc 2.35 `stdlib/exit.c`, `__call_tls_dtors`;
    /// Apple Libc `stdlib/FreeBSD/exit.c`, `_tlv_exit`).
    #[cfg(unix)]
    extern "C" fn free_env_at_exit() {
        use crate::api::odbc_types::{SQL_HANDLE_DBC, SQL_HANDLE_ENV, SQL_HANDLE_STMT};
        use crate::api::{SQLDisconnect, SQLFreeHandle};

        let destroyed = EXIT_PROBE.try_with(|_| ()).is_err();
        let stmt = EXIT_STMT.swap(std::ptr::null_mut(), Ordering::SeqCst);
        if !stmt.is_null() {
            let free = unsafe { SQLFreeHandle(SQL_HANDLE_STMT, stmt) };
            println!("exit handler: SQLFreeHandle(STMT)={free}");
        }
        let dbc = EXIT_DBC.swap(std::ptr::null_mut(), Ordering::SeqCst);
        if !dbc.is_null() {
            let disconnect = unsafe { SQLDisconnect(dbc) };
            let free = unsafe { SQLFreeHandle(SQL_HANDLE_DBC, dbc) };
            println!("exit handler: SQLDisconnect={disconnect} SQLFreeHandle(DBC)={free}");
        }
        let env = EXIT_ENV.swap(std::ptr::null_mut(), Ordering::SeqCst);
        let rc = unsafe { SQLFreeHandle(SQL_HANDLE_ENV, env) };
        println!("exit handler: thread-locals destroyed={destroyed} SQLFreeHandle(ENV)={rc}");
    }

    /// Connects and queries, then really exits with the ENV still allocated, as
    /// mssql-python does on Linux. In `open` mode the connection and its open
    /// cursor are left for the exit handler, as a host that never closes them
    /// would; in `stmt` mode the handler also frees that statement itself,
    /// first, as a host releasing its handles child-first would. `inflight`
    /// does the same with only the first of three rows fetched, so the free
    /// must drain the rest through the async runtime; `prepared` leaves a
    /// prepared statement with its cursor closed, so the free must send
    /// `sp_unprepare` through it. Both return `SQL_ERROR` on glibc and macOS,
    /// a tracked gap (AB#52257). In `worker`
    /// mode another thread does all of that work, so the late free is the
    /// exiting thread's first driver call; std's thread handle on the exiting
    /// thread, which other code has used, is destroyed by then.
    #[cfg(unix)]
    fn exit_with_env_freed_by_atexit_handler(mode: &str) -> ! {
        if mode == "worker" {
            std::thread::spawn(|| connect_and_query("closed"))
                .join()
                .unwrap();
            let _ = std::thread::current();
        } else {
            connect_and_query(mode);
        }
        EXIT_PROBE.with(|_| ());
        assert_eq!(unsafe { libc::atexit(free_env_at_exit) }, 0);
        std::process::exit(0)
    }

    /// Leaves the ENV for the exit handler, plus the DBC in `open` mode and
    /// the DBC and its STMT in `stmt`, `inflight` and `prepared` modes.
    #[cfg(unix)]
    fn connect_and_query(mode: &str) {
        use crate::api::odbc_types::{
            SQL_ATTR_ODBC_VERSION, SQL_C_SLONG, SQL_DRIVER_NOPROMPT, SQL_HANDLE_DBC,
            SQL_HANDLE_ENV, SQL_HANDLE_STMT, SQL_NTS, SQL_NULL_HANDLE, SQL_OV_ODBC3_80,
            SQL_SUCCESS, SQL_SUCCESS_WITH_INFO, SqlHandle,
        };
        use crate::api::{
            SQLAllocHandle, SQLCloseCursor, SQLDisconnect, SQLDriverConnectW, SQLExecDirectW,
            SQLExecute, SQLFetch, SQLFreeHandle, SQLGetData, SQLPrepareW, SQLSetEnvAttr,
        };

        let server_runtime = tokio::runtime::Runtime::new().unwrap();
        let address = server_runtime.block_on(async {
            let server = mssql_mock_tds::MockTdsServer::new("127.0.0.1:0")
                .await
                .unwrap();
            let address = server.local_addr();
            server.query_registry().lock().await.register(
                "SELECT rows",
                mssql_mock_tds::QueryResponse::new(
                    vec![mssql_mock_tds::ColumnDefinition::new(
                        "",
                        mssql_mock_tds::SqlDataType::Int,
                    )],
                    (1..=3)
                        .map(|v| {
                            mssql_mock_tds::Row::new(vec![mssql_mock_tds::ColumnValue::Int(v)])
                        })
                        .collect(),
                ),
            );
            tokio::spawn(server.run());
            address
        });
        std::mem::forget(server_runtime);

        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
        let mut env: SqlHandle = std::ptr::null_mut();
        let mut dbc: SqlHandle = std::ptr::null_mut();
        let mut stmt: SqlHandle = std::ptr::null_mut();
        let connection_string = wide(&crate::test_support::cs(&format!(
            "Server=tcp:{},{};UID=sa;<PW>=unused;Encrypt=no;TrustServerCertificate=yes;",
            address.ip(),
            address.port()
        )));
        let query = wide(if mode == "inflight" {
            "SELECT rows"
        } else {
            "SELECT 1"
        });
        let mut value = 0_i32;
        unsafe {
            assert_eq!(
                SQLAllocHandle(SQL_HANDLE_ENV, SQL_NULL_HANDLE, &mut env),
                SQL_SUCCESS
            );
            assert_eq!(
                SQLSetEnvAttr(
                    env,
                    SQL_ATTR_ODBC_VERSION,
                    SQL_OV_ODBC3_80 as usize as *mut std::ffi::c_void,
                    0
                ),
                SQL_SUCCESS
            );
            assert_eq!(SQLAllocHandle(SQL_HANDLE_DBC, env, &mut dbc), SQL_SUCCESS);
            let rc = SQLDriverConnectW(
                dbc,
                std::ptr::null_mut(),
                connection_string.as_ptr(),
                SQL_NTS,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                SQL_DRIVER_NOPROMPT,
            );
            assert!(matches!(rc, SQL_SUCCESS | SQL_SUCCESS_WITH_INFO), "{rc}");
            assert_eq!(SQLAllocHandle(SQL_HANDLE_STMT, dbc, &mut stmt), SQL_SUCCESS);
            if mode == "prepared" {
                assert_eq!(
                    SQLPrepareW(stmt, query.as_ptr(), SQL_NTS.into()),
                    SQL_SUCCESS
                );
                assert_eq!(SQLExecute(stmt), SQL_SUCCESS);
            } else {
                assert_eq!(
                    SQLExecDirectW(stmt, query.as_ptr(), SQL_NTS.into()),
                    SQL_SUCCESS
                );
            }
            assert_eq!(SQLFetch(stmt), SQL_SUCCESS);
            assert_eq!(
                SQLGetData(
                    stmt,
                    1,
                    SQL_C_SLONG,
                    (&mut value as *mut i32).cast(),
                    4,
                    std::ptr::null_mut()
                ),
                SQL_SUCCESS
            );
            if mode == "closed" {
                assert_eq!(SQLFreeHandle(SQL_HANDLE_STMT, stmt), SQL_SUCCESS);
                assert_eq!(SQLDisconnect(dbc), SQL_SUCCESS);
                assert_eq!(SQLFreeHandle(SQL_HANDLE_DBC, dbc), SQL_SUCCESS);
            } else {
                if mode == "prepared" {
                    assert_eq!(SQLCloseCursor(stmt), SQL_SUCCESS);
                }
                if matches!(mode, "stmt" | "inflight" | "prepared") {
                    EXIT_STMT.store(stmt, Ordering::SeqCst);
                }
                EXIT_DBC.store(dbc, Ordering::SeqCst);
            }
        }
        assert_eq!(value, 1);
        EXIT_ENV.store(env, Ordering::SeqCst);
    }

    /// AB#50473: returning from a test never reaches the exit order above, so
    /// the child really exits and frees its handles from an `atexit` handler.
    #[cfg(unix)]
    #[test]
    fn freeing_the_env_during_process_exit_after_tracing_succeeds() {
        const CHILD: &str = "MSSQLODBC_EXIT_FREE_CHILD";
        const TEST_NAME: &str =
            "tracing_init::tests::freeing_the_env_during_process_exit_after_tracing_succeeds";
        if let Some(mode) = std::env::var_os(CHILD) {
            exit_with_env_freed_by_atexit_handler(mode.to_str().unwrap());
        }

        for mode in ["closed", "open", "stmt", "inflight", "prepared", "worker"] {
            let executed = if mode == "prepared" {
                "SQLExecute called"
            } else {
                "SQLExecDirectW called"
            };
            let dir = test_directory(&format!("exit-free-{mode}"));
            for sink in ["off", "stderr", "file"] {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", TEST_NAME, "--nocapture"])
                    .env(CHILD, mode)
                    .env(ENV_TRACE_LEVEL, "debug")
                    .env_remove(ENV_TRACE)
                    .env_remove(ENV_TRACE_DIR)
                    .env_remove("RUST_BACKTRACE");
                if sink != "off" {
                    child.env(ENV_TRACE, "true");
                }
                if sink == "file" {
                    child.env(ENV_TRACE_DIR, &dir);
                }
                let output = child.output().unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let leg = format!("{mode}/{sink}");
                assert!(
                    output.status.success(),
                    "{leg}: {:?}\n{stdout}\n{stderr}",
                    output.status
                );
                // glibc and macOS destroy the exiting thread's thread-locals
                // before the handler; other C runtimes may not, so only they pin
                // the order.
                let tls_destroyed = cfg!(any(
                    all(target_os = "linux", target_env = "gnu"),
                    target_os = "macos"
                ));
                // Draining a still-open result, or releasing a prepared plan,
                // needs Tokio, whose context thread-local is gone by then:
                // `Handle::enter` panics and the free reports SQL_ERROR, with or
                // without tracing. Nothing aborts, and the frees after it still
                // succeed.
                let drain_fails = matches!(mode, "inflight" | "prepared") && tls_destroyed;
                assert_eq!(
                    stderr.matches("panicked").count(),
                    usize::from(drain_fails),
                    "{leg}: {stderr}"
                );
                if drain_fails {
                    assert!(
                        stderr
                            .contains("The Tokio context thread-local variable has been destroyed"),
                        "{leg}: {stderr}"
                    );
                }
                let destroyed = if tls_destroyed { "true" } else { "" };
                assert!(
                    stdout.contains(&format!(
                        "exit handler: thread-locals destroyed={destroyed}"
                    )) && stdout.contains("SQLFreeHandle(ENV)=0"),
                    "{leg}: {stdout}"
                );
                assert_eq!(
                    stdout.contains("exit handler: SQLDisconnect=0 SQLFreeHandle(DBC)=0"),
                    matches!(mode, "open" | "stmt" | "inflight" | "prepared"),
                    "{leg}: {stdout}"
                );
                let stmt_free = match mode {
                    "inflight" | "prepared" if drain_fails => "-1",
                    "stmt" | "inflight" | "prepared" => "0",
                    _ => "none",
                };
                assert_eq!(
                    stdout
                        .lines()
                        .find_map(|line| line.strip_prefix("exit handler: SQLFreeHandle(STMT)="))
                        .unwrap_or("none"),
                    stmt_free,
                    "{leg}: {stdout}"
                );
                if sink == "stderr" {
                    assert!(stderr.contains(executed), "{leg}: {stderr}");
                }
            }
            let trace = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
                .collect::<String>();
            assert!(trace.contains(executed), "{mode}: {trace}");
            remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn group_and_world_writable_trace_directories_are_allowed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = test_directory("writable");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(validate_trace_directory(&dir).is_ok());

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(validate_trace_directory(&dir).is_ok());

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(validate_trace_directory(&dir).is_ok());
        remove_dir_all(dir).unwrap();
    }
}
