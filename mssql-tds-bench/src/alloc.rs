// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Allocation counting for the MARS workloads. A bench binary that installs
//! [`CountingAlloc`] as its `#[global_allocator]` reports how many heap
//! allocations, and how many bytes, one iteration of a workload costs on every
//! thread of the process, the driver's own tasks included. It counts only
//! while [`record_allocations`] counts, so a timed iteration pays one relaxed
//! load per allocation rather than two atomic additions.

use std::alloc::{GlobalAlloc, Layout, System};
use std::env;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use serde_json::json;

static COUNTING: AtomicBool = AtomicBool::new(false);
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
    if COUNTING.load(Relaxed) {
        ALLOCATIONS.fetch_add(1, Relaxed);
        BYTES.fetch_add(bytes as u64, Relaxed);
    }
}

fn totals() -> (u64, u64) {
    (ALLOCATIONS.load(Relaxed), BYTES.load(Relaxed))
}

/// Counting stays on only while this lives, also when a counted routine
/// panics.
struct Counting;

impl Counting {
    fn start() -> Self {
        COUNTING.store(true, Relaxed);
        Self
    }
}

impl Drop for Counting {
    fn drop(&mut self) {
        COUNTING.store(false, Relaxed);
    }
}

/// The allocations and bytes per iteration of `iterations` runs of `routine`,
/// each given a fresh `setup()` input built and dropped outside the count.
/// Work `routine` hands to another thread counts when it allocates before
/// `routine` returns, as a driver task does before the response it completes.
fn counted<T>(
    iterations: u64,
    mut setup: impl FnMut() -> T,
    mut routine: impl FnMut(&mut T),
) -> (f64, f64) {
    assert!(iterations > 0, "no iterations to count");
    let counting = Counting::start();
    let before = totals().0;
    drop(std::hint::black_box(Box::new(0u64)));
    assert!(
        totals().0 > before,
        "CountingAlloc is not this binary's global allocator"
    );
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
    drop(counting);
    let per_iteration = |total: u64| total as f64 / iterations as f64;
    (per_iteration(allocations), per_iteration(bytes))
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
    setup: impl FnMut() -> T,
    routine: impl FnMut(&mut T),
) {
    if !env::args_os().any(|arg| arg == "--bench") {
        return;
    }
    let (allocations, bytes) = counted(iterations, setup, routine);
    println!(
        "{id}: {allocations:.1} allocations, {:.1} KiB allocated per iteration",
        bytes / 1024.0
    );
    crate::record(
        "allocations",
        id,
        json!({
            "iterations": iterations,
            "allocations_per_iteration": allocations,
            "bytes_per_iteration": bytes,
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::{COUNTING, counted, totals};
    use std::sync::Arc;
    use std::sync::atomic::{
        AtomicBool,
        Ordering::{Acquire, Relaxed, Release},
    };
    use std::thread;

    // lib.rs installs CountingAlloc in this test binary, and nextest runs each
    // test in a process of its own, so nothing else allocates meanwhile.

    fn allocate(times: usize) {
        for _ in 0..times {
            drop(std::hint::black_box(Box::new([0u8; 64])));
        }
    }

    #[test]
    fn a_pass_counts_exactly_what_its_routine_allocates() {
        assert_eq!(counted(4, || (), |_| allocate(3)), (3.0, 192.0));
    }

    #[test]
    fn a_pass_counts_a_reallocation_and_the_size_it_grows_to() {
        let grow = |_: &mut ()| {
            let mut buffer = std::hint::black_box(Vec::<u8>::with_capacity(64));
            buffer.reserve_exact(192);
            drop(std::hint::black_box(buffer));
        };
        assert_eq!(counted(2, || (), grow), (2.0, 256.0));
    }

    #[test]
    fn a_pass_counts_work_its_routine_hands_to_a_running_thread() {
        let flag = || Arc::new(AtomicBool::new(false));
        let (go, done, finish) = (flag(), flag(), flag());
        let worker = {
            let (go, done, finish) = (go.clone(), done.clone(), finish.clone());
            thread::spawn(move || {
                while !go.load(Acquire) {
                    thread::park();
                }
                allocate(5);
                done.store(true, Release);
                while !finish.load(Acquire) {
                    thread::park();
                }
            })
        };
        let counts = counted(
            1,
            || (),
            |_| {
                go.store(true, Release);
                worker.thread().unpark();
                while !done.load(Acquire) {
                    thread::yield_now();
                }
            },
        );
        finish.store(true, Release);
        worker.thread().unpark();
        worker.join().unwrap();
        assert_eq!(counts, (5.0, 320.0));
    }

    #[test]
    fn setup_and_dropping_its_input_are_not_counted() {
        assert_eq!(counted(3, || vec![Box::new(1u64); 10], |_| {}), (0.0, 0.0));
    }

    #[test]
    fn nothing_counts_outside_a_pass_whether_it_ends_or_panics() {
        let uncounted = || {
            let before = totals();
            allocate(2);
            totals() == before
        };
        assert!(uncounted(), "before any pass");
        counted(1, || (), |_| allocate(1));
        assert!(uncounted(), "after a pass");
        let panicked = std::panic::catch_unwind(|| counted(1, || (), |_| panic!("routine")));
        assert!(panicked.is_err());
        assert!(!COUNTING.load(Relaxed), "a panic ends the pass");
        assert!(uncounted(), "after a panicked pass");
    }
}
