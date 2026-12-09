// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Allocation counting for the MARS workloads. A bench binary that installs
//! [`CountingAlloc`] as its `#[global_allocator]` reports how many heap
//! allocations, and how many bytes, one iteration of a workload costs on every
//! thread of the process, the driver's own tasks included.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::{env, fs, path::PathBuf};

use serde_json::{Value, json};

use crate::mode;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

/// The system allocator, counting each allocation and reallocation and the
/// bytes it requests.
pub struct CountingAlloc;

// SAFETY: every method forwards its arguments unchanged to `System`, which
// upholds the `GlobalAlloc` contract.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: the caller's layout is passed through unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: the caller's layout is passed through unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size);
        // SAFETY: `ptr` came from this allocator, which is `System`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from this allocator, which is `System`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn count(bytes: usize) {
    ALLOCATIONS.fetch_add(1, Relaxed);
    BYTES.fetch_add(bytes as u64, Relaxed);
}

fn totals() -> (u64, u64) {
    (ALLOCATIONS.load(Relaxed), BYTES.load(Relaxed))
}

/// Counts `iterations` runs of `routine`, each given a fresh `setup()` input
/// built and dropped outside the count, and reports the allocations and bytes
/// per iteration on stdout. Under `CRITERION_HOME`, as `native-perf` runs it,
/// they are also recorded by `id` in `allocations-mars_<off|on>.json`.
///
/// Call it only for a benchmark Criterion measured: a filter skips the
/// benchmark but not this call. Criterion's test mode (no `--bench`) counts
/// nothing.
pub fn record_allocations<T>(
    id: &str,
    iterations: u64,
    mut setup: impl FnMut() -> T,
    mut routine: impl FnMut(&mut T),
) {
    if !env::args_os().any(|arg| arg == "--bench") {
        return;
    }
    let before = totals().0;
    drop(std::hint::black_box(Box::new(0u64)));
    assert!(
        totals().0 > before,
        "{id}: CountingAlloc is not this binary's global allocator"
    );
    assert!(iterations > 0, "{id}: no iterations to count");
    let (mut allocations, mut bytes) = (0, 0);
    for _ in 0..iterations {
        let mut input = setup();
        let start = totals();
        routine(&mut input);
        let end = totals();
        allocations += end.0 - start.0;
        bytes += end.1 - start.1;
        drop(input);
    }
    let per_iteration = |total: u64| total as f64 / iterations as f64;
    let (allocations, bytes) = (per_iteration(allocations), per_iteration(bytes));
    println!(
        "{id}: {allocations:.1} allocations, {:.1} KiB allocated per iteration",
        bytes / 1024.0
    );
    let Some(home) = env::var_os("CRITERION_HOME") else {
        return;
    };
    let mode = if mode::mars_enabled() { "on" } else { "off" };
    let path = PathBuf::from(home).join(format!("allocations-mars_{mode}.json"));
    let mut recorded: BTreeMap<String, Value> = match fs::read(&path) {
        Ok(existing) => serde_json::from_slice(&existing).expect("invalid allocation record"),
        Err(_) => BTreeMap::new(),
    };
    recorded.insert(
        id.to_owned(),
        json!({
            "iterations": iterations,
            "allocations_per_iteration": allocations,
            "bytes_per_iteration": bytes,
        }),
    );
    fs::write(
        &path,
        serde_json::to_vec_pretty(&recorded).expect("allocation record"),
    )
    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
}
