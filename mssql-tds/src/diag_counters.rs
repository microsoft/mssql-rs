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
