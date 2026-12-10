//! Verifies that hot-path bitstream scanning and SPS parsing perform zero heap
//! allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use kestrel_decode::bench_support::{
    PlanarSource, fill_nv12_from_yuv420p, fill_p010_from_yuv420p10le, h265_sps_visible_size,
};
use kestrel_decode::{Codec, Nv12Planes, P010Planes, contains_keyframe};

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

#[test]
fn steady_state_plane_conversion_does_not_allocate() {
    let (width, height) = (128usize, 64usize);
    let chroma_width = width / 2;
    let chroma_height = height / 2;
    let y = vec![0x40u8; width * height];
    let u = vec![0x80u8; chroma_width * chroma_height];
    let v = vec![0x80u8; chroma_width * chroma_height];
    let nv12_src = PlanarSource {
        y: &y,
        y_stride: width,
        u: &u,
        u_stride: chroma_width,
        v: &v,
        v_stride: chroma_width,
        width,
        chroma_width,
        height,
    };
    let mut nv12 = Nv12Planes::default();
    fill_nv12_from_yuv420p(&nv12_src, &mut nv12);
    let ((), allocs) = count_allocs(|| fill_nv12_from_yuv420p(&nv12_src, &mut nv12));
    assert_eq!(allocs, 0);

    let y10 = vec![0x01u8; width * 2 * height];
    let u10 = vec![0x02u8; chroma_width * 2 * chroma_height];
    let v10 = vec![0x03u8; chroma_width * 2 * chroma_height];
    let p010_src = PlanarSource {
        y: &y10,
        y_stride: width * 2,
        u: &u10,
        u_stride: chroma_width * 2,
        v: &v10,
        v_stride: chroma_width * 2,
        width,
        chroma_width,
        height,
    };
    let mut p010 = P010Planes::default();
    fill_p010_from_yuv420p10le(&p010_src, &mut p010);
    let ((), allocs) = count_allocs(|| fill_p010_from_yuv420p10le(&p010_src, &mut p010));
    assert_eq!(allocs, 0);
}
