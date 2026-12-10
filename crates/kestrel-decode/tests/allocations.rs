//! Verifies that hot-path bitstream scanning and SPS parsing perform zero heap
//! allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use kestrel_decode::bench_support::h265_sps_visible_size;
use kestrel_decode::{Codec, contains_keyframe};

struct CountingAlloc;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
    static TRACKING: Cell<bool> = const { Cell::new(false) };
}

// SAFETY: delegates all allocation calls directly to `System`.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        TRACKING.with(|tracking| {
            if tracking.get() {
                ALLOCS.with(|count| count.set(count.get() + 1));
            }
        });
        // SAFETY: caller upholds `GlobalAlloc::alloc` preconditions.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: caller upholds `GlobalAlloc::dealloc` preconditions.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        TRACKING.with(|tracking| {
            if tracking.get() {
                ALLOCS.with(|count| count.set(count.get() + 1));
            }
        });
        // SAFETY: caller upholds `GlobalAlloc::realloc` preconditions.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

fn count_allocs<T>(f: impl FnOnce() -> T) -> (T, usize) {
    ALLOCS.with(|count| count.set(0));
    TRACKING.with(|tracking| tracking.set(true));
    let result = f();
    TRACKING.with(|tracking| tracking.set(false));
    let allocs = ALLOCS.with(Cell::get);
    (result, allocs)
}

const CROPPED_SPS: [u8; 45] = [
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x96, 0xa0, 0x01, 0x0f, 0x20, 0x02, 0x1e, 0x77, 0x26, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0xc0,
    0x5a, 0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x32, 0x10,
];

#[test]
fn bitstream_keyframe_and_sps_parsing_do_not_allocate() {
    let mut h265_keyframe = vec![0, 0, 0, 1, 0x40, 1, 9, 9, 0, 0, 1];
    h265_keyframe.extend_from_slice(&CROPPED_SPS);
    h265_keyframe.extend_from_slice(&[0, 0, 1, 19 << 1, 1, 0xaa]);
    h265_keyframe.resize(4096, 0x55);

    let mut h265_pframe = vec![0x55u8; 4096];
    h265_pframe[..11].copy_from_slice(&[0, 0, 0, 1, 35 << 1, 1, 0x50, 0, 0, 1, 1 << 1]);

    let mut h264_pframe = vec![0x55u8; 4096];
    h264_pframe[..10].copy_from_slice(&[0, 0, 0, 1, 0x09, 0x10, 0, 0, 1, 0x41]);

    let av1_key = [0x12, 0x00, 0x0a, 0x02, 0x00, 0x00, 0x32, 0x02, 0x10, 0xaa];

    let (is_kf, allocs) = count_allocs(|| contains_keyframe(Codec::H265, &h265_keyframe));
    assert!(is_kf);
    assert_eq!(allocs, 0);

    let (is_kf, allocs) = count_allocs(|| contains_keyframe(Codec::H265, &h265_pframe));
    assert!(!is_kf);
    assert_eq!(allocs, 0);

    let (is_kf, allocs) = count_allocs(|| contains_keyframe(Codec::H264, &h264_pframe));
    assert!(!is_kf);
    assert_eq!(allocs, 0);

    let (is_kf, allocs) = count_allocs(|| contains_keyframe(Codec::Av1, &av1_key));
    assert!(is_kf);
    assert_eq!(allocs, 0);

    let (size, allocs) = count_allocs(|| h265_sps_visible_size(&h265_keyframe));
    assert_eq!(size, Some((2164, 2162)));
    assert_eq!(allocs, 0);

    let (size, allocs) = count_allocs(|| h265_sps_visible_size(&h265_pframe));
    assert_eq!(size, None);
    assert_eq!(allocs, 0);
}
