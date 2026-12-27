//! Verifies that client frame-pairing hot paths perform zero heap allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use kestrel_client_core::FrameTiming;
use kestrel_client_core::bench_support::{SlotPairingHarness, pair_frames};

struct CountingAlloc;

static ALLOCS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Delegates directly to `System` while incrementing an atomic counter.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: Forwards unchanged `layout` to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwards unchanged arguments to the system allocator.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn count_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let before = ALLOCS.load(Ordering::SeqCst);
    let result = f();
    let after = ALLOCS.load(Ordering::SeqCst);
    (result, after.saturating_sub(before))
}

#[test]
fn frame_pairing_and_slot_selection_do_not_allocate() {
    const PERIOD_NS: i64 = 8_333_333;
    let t0 = 1_000_000_000i64;
    let timing = FrameTiming {
        predicted_display_time: t0 + 3 * PERIOD_NS,
        predicted_display_period_ns: PERIOD_NS,
    };
    let four = [t0, t0 + PERIOD_NS, t0 + 2 * PERIOD_NS, t0 + 3 * PERIOD_NS];

    let (picked, allocs) = count_allocs(|| pair_frames([&four, &four], [None, None], &timing));
    assert_eq!(picked, [Some(3), Some(3)]);
    assert_eq!(allocs, 0, "pair_frames allocated {allocs} times");

    let mut harness = SlotPairingHarness::new();
    // Warm up once, then verify steady-state 1x1 pairing and 3x3 superseding
    // perform zero heap allocations.
    assert_eq!(harness.step(1, &timing), 2);
    assert_eq!(harness.step(3, &timing), 2);

    let (count_1x1, allocs_1x1) = count_allocs(|| harness.step(1, &timing));
    assert_eq!(count_1x1, 2);
    assert_eq!(
        allocs_1x1, 0,
        "choose_from_slots 1x1 allocated {allocs_1x1} times"
    );

    let (count_3x3, allocs_3x3) = count_allocs(|| harness.step(3, &timing));
    assert_eq!(count_3x3, 2);
    assert_eq!(
        allocs_3x3, 0,
        "choose_from_slots 3x3 supersede allocated {allocs_3x3} times"
    );
}
