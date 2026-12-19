// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! SCRATCH, never merge: process-wide counters for diagnosing the #939 Windows
//! Arrow slow mode. `mssqlodbc` prints [`dump`] to stderr when a DBC is freed.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        $(pub static $name: AtomicU64 = AtomicU64::new(0);)*
        pub fn dump() -> String {
            let mut out = String::new();
            $(out.push_str(&format!("{}={} ", stringify!($name), $name.load(Relaxed)));)*
            out
        }
    };
}

counters!(
    PKT_CALLS,
    PKT_READS,
    PKT_READ_BYTES,
    PKT_NS,
    PKT_CYCLES,
    RD_LT1460,
    RD_LT4K,
    RD_LT16K,
    RD_GE16K,
    TLS_POLLS,
    TLS_SOCK_POLLS,
    TLS_SOCK_PENDING,
    TLS_SOCK_BYTES,
    TLS_SOCK_NS,
    TLS_SOCK_CYCLES,
    TLS_DECRYPT,
    TLS_DECRYPT_NS,
    TLS_NEED_MORE,
    TLS_PLAIN_LEFT,
    TLS_ENC_CAP,
    SHIFT_CALLS,
    SHIFT_BYTES,
    ROW_TRY_READY,
    ROW_TRY_PENDING,
    ROW_TRY_END,
    ROW_ASYNC,
    ROW_FINISH,
    ROW_FINISH_PREFIX,
    ROW_READ_COL,
    DRV_CALLS,
    DRV_CYCLES,
    DRV_FETCH_CALLS,
    DRV_FETCH_CYCLES,
);

#[inline]
pub fn add(counter: &AtomicU64, value: u64) {
    counter.fetch_add(value, Relaxed);
}

#[inline]
pub fn set_max(counter: &AtomicU64, value: u64) {
    counter.fetch_max(value, Relaxed);
}

pub fn read_bucket(bytes: usize) {
    let counter = match bytes {
        0..1460 => &RD_LT1460,
        1460..4096 => &RD_LT4K,
        4096..16384 => &RD_LT16K,
        _ => &RD_GE16K,
    };
    add(counter, 1);
}

/// Calling thread's lifetime totals and process memory counters, appended to
/// the dump so slow and fast processes can be compared on kernel time and
/// page faults.
pub fn thread_and_process() -> String {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> isize;
            fn GetCurrentProcess() -> isize;
            fn GetThreadTimes(
                thread: isize,
                creation: *mut u64,
                exit: *mut u64,
                kernel: *mut u64,
                user: *mut u64,
            ) -> i32;
            fn K32GetProcessMemoryInfo(
                process: isize,
                counters: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        let mut memory = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            ..Default::default()
        };
        // SAFETY: pseudo-handles are always valid for the calling thread and
        // process, and every out-pointer refers to a live local of the right size.
        unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            );
            K32GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, memory.cb);
        }
        format!(
            "THR_KERNEL_100NS={kernel} THR_USER_100NS={user} THR_CYCLES={} PAGE_FAULTS={} PEAK_WS={} COMMIT={} PEAK_COMMIT={}",
            thread_cycles(),
            memory.page_fault_count,
            memory.peak_working_set_size,
            memory.pagefile_usage,
            memory.peak_pagefile_usage,
        )
    }
    #[cfg(not(windows))]
    {
        String::new()
    }
}

/// CPU cycles this thread has run, for attributing CPU to a code region.
pub fn thread_cycles() -> u64 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryThreadCycleTime(thread: isize, cycles: *mut u64) -> i32;
            fn GetCurrentThread() -> isize;
        }
        let mut cycles = 0u64;
        // SAFETY: GetCurrentThread returns a pseudo-handle that is always valid
        // for the calling thread, and `cycles` outlives the call.
        unsafe {
            QueryThreadCycleTime(GetCurrentThread(), &mut cycles);
        }
        cycles
    }
    #[cfg(not(windows))]
    {
        0
    }
}

pub static READ_BUF_PTR: AtomicU64 = AtomicU64::new(0);
pub static TLS_ENC_PTR: AtomicU64 = AtomicU64::new(0);
pub static TLS_PLAIN_PTR: AtomicU64 = AtomicU64::new(0);

static OP_STATE: std::sync::Mutex<OpState> = std::sync::Mutex::new(OpState {
    index: 0,
    fetch_cycles: 0,
    fetch_calls: 0,
    binds: String::new(),
    log: String::new(),
    proc_cycles: 0,
    thr_cycles: 0,
});

struct OpState {
    index: u64,
    fetch_cycles: u64,
    fetch_calls: u64,
    binds: String,
    log: String,
    proc_cycles: u64,
    thr_cycles: u64,
}

/// Records one `SQLBindCol` target, for the per-operation address log.
pub fn note_bind(column: u16, target: usize, indicator: usize) {
    if target == 0 {
        return;
    }
    if let Ok(mut state) = OP_STATE.lock() {
        state
            .binds
            .push_str(&format!("{column}:{target:x}:{indicator:x},"));
    }
}

/// Closes the current operation's log line at an execute boundary.
pub fn op_boundary() {
    let Ok(mut state) = OP_STATE.lock() else {
        return;
    };
    let cycles = DRV_FETCH_CYCLES.load(Relaxed);
    let calls = DRV_FETCH_CALLS.load(Relaxed);
    let (dc, dn) = (cycles - state.fetch_cycles, calls - state.fetch_calls);
    let (proc, thr) = (process_cycles(), thread_cycles());
    if dn > 0 {
        let line = format!(
            "op={} fetch_cyc={dc} fetch_calls={dn} proc_cyc={} thr_cyc={} wr_tsc={} wr_calls={} row_tsc={} rows={} cpu={} cpu_switches={} sp={:x} rbuf={:x} enc={:x} plain={:x} binds={}\n",
            state.index,
            proc - state.proc_cycles,
            thr - state.thr_cycles,
            WR_TSC.swap(0, Relaxed),
            WR_CALLS.swap(0, Relaxed),
            ROW_TSC.swap(0, Relaxed),
            ROW_CALLS.swap(0, Relaxed),
            current_cpu(),
            CPU_SWITCHES.swap(0, Relaxed),
            &state as *const _ as u64,
            READ_BUF_PTR.load(Relaxed),
            TLS_ENC_PTR.load(Relaxed),
            TLS_PLAIN_PTR.load(Relaxed),
            state.binds
        );
        state.log.push_str(&line);
    }
    state.index += 1;
    state.proc_cycles = proc;
    state.thr_cycles = thr;
    state.fetch_cycles = cycles;
    state.fetch_calls = calls;
    state.binds.clear();
}

/// Writes the per-operation log to `%S2_ADDR_DIR%\addr-<pid>.txt`, if set.
pub fn flush_op_log() {
    op_boundary();
    let Ok(dir) = std::env::var("S2_ADDR_DIR") else {
        if let Ok(state) = OP_STATE.lock() {
            for line in state.log.lines() {
                eprintln!("S2OP {line}");
            }
        }
        return;
    };
    let Ok(state) = OP_STATE.lock() else { return };
    let path = std::path::Path::new(&dir).join(format!("addr-{}.txt", std::process::id()));
    let _ = std::fs::write(path, &state.log);
}

pub static WR_CALLS: AtomicU64 = AtomicU64::new(0);
pub static WR_TSC: AtomicU64 = AtomicU64::new(0);
pub static ROW_CALLS: AtomicU64 = AtomicU64::new(0);
pub static ROW_TSC: AtomicU64 = AtomicU64::new(0);
pub static CPU_LAST: AtomicU64 = AtomicU64::new(u64::MAX);
pub static CPU_SWITCHES: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
pub fn tsc() -> u64 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: rdtsc has no preconditions on x86_64.
    unsafe {
        core::arch::x86_64::_rdtsc()
    }
    #[cfg(not(target_arch = "x86_64"))]
    0
}

pub fn current_cpu() -> u64 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcessorNumber() -> u32;
        }
        // SAFETY: no arguments, no preconditions.
        u64::from(unsafe { GetCurrentProcessorNumber() })
    }
    #[cfg(not(windows))]
    0
}

/// Times every decode-sink call, so fetch time splits into TDS parsing and
/// the consumer's conversion and stores.
pub struct TimedWriter<'w, W: crate::datatypes::row_writer::RowWriter + ?Sized>(pub &'w mut W);

macro_rules! timed {
    ($self:ident, $call:expr) => {{
        let start = tsc();
        let result = $call;
        WR_TSC.fetch_add(tsc().wrapping_sub(start), Relaxed);
        WR_CALLS.fetch_add(1, Relaxed);
        result
    }};
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(fn $name(&mut self, $($arg: $ty),*) { timed!(self, self.0.$name($($arg),*)) })*
    };
}

impl<W: crate::datatypes::row_writer::RowWriter + ?Sized> crate::datatypes::row_writer::RowWriter
    for TimedWriter<'_, W>
{
    forward! {
        write_null(col: usize);
        write_bool(col: usize, val: bool);
        write_u8(col: usize, val: u8);
        write_i16(col: usize, val: i16);
        write_i32(col: usize, val: i32);
        write_i64(col: usize, val: i64);
        write_f32(col: usize, val: f32);
        write_f64(col: usize, val: f64);
        write_string(col: usize, bytes: std::borrow::Cow<'_, [u8]>, encoding_type: crate::datatypes::sql_string::EncodingType);
        write_bytes(col: usize, bytes: std::borrow::Cow<'_, [u8]>);
        write_decimal(col: usize, val: crate::datatypes::decoder::DecimalParts);
        write_numeric(col: usize, val: crate::datatypes::decoder::DecimalParts);
        write_date(col: usize, val: crate::datatypes::column_values::SqlDate);
        write_time(col: usize, val: crate::datatypes::column_values::SqlTime);
        write_datetime(col: usize, val: crate::datatypes::column_values::SqlDateTime);
        write_smalldatetime(col: usize, val: crate::datatypes::column_values::SqlSmallDateTime);
        write_datetime2(col: usize, val: crate::datatypes::column_values::SqlDateTime2);
        write_datetimeoffset(col: usize, val: crate::datatypes::column_values::SqlDateTimeOffset);
        write_money(col: usize, val: crate::datatypes::column_values::SqlMoney);
        write_smallmoney(col: usize, val: crate::datatypes::column_values::SqlSmallMoney);
        write_uuid(col: usize, val: uuid::Uuid);
        write_xml(col: usize, val: crate::datatypes::column_values::SqlXml);
        write_json(col: usize, val: crate::datatypes::sql_json::SqlJson);
        write_vector(col: usize, val: crate::datatypes::sql_vector::SqlVector);
        write_variant_base_type(col: usize, base: crate::datatypes::sqldatatypes::TdsDataType);
        end_row();
        commit_value(col: usize, complete: bool);
    }

    fn value_destination<'a>(
        &'a mut self,
        col: usize,
        kind: crate::datatypes::row_writer::ValueKind<'_>,
        length: usize,
    ) -> Option<&'a mut [std::mem::MaybeUninit<u8>]> {
        self.0.value_destination(col, kind, length)
    }
}

/// CPU cycles of every thread in this process.
pub fn process_cycles() -> u64 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryProcessCycleTime(process: isize, cycles: *mut u64) -> i32;
            fn GetCurrentProcess() -> isize;
        }
        let mut cycles = 0u64;
        // SAFETY: the pseudo-handle is always valid and cycles outlives the call.
        unsafe {
            QueryProcessCycleTime(GetCurrentProcess(), &mut cycles);
        }
        cycles
    }
    #[cfg(not(windows))]
    {
        0
    }
}
