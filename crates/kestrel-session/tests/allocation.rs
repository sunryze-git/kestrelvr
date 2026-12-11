//! Hot-path pose prediction and frame pacing run on Monado's IPC,
//! compositor, and event threads and must not allocate on the heap.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f32::consts::FRAC_PI_2;

use glam::Quat;
use kestrel_proto::Pose;
use kestrel_session::pacing::{FramePacer, HeadsetTiming, SentFrame};
use kestrel_session::pose::{Motion, PoseHistory};
use kestrel_transport::Eye;

const MS: i64 = 1_000_000;
const PERIOD_NS: i64 = 11_111_111;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call is forwarded to `System`, which upholds the contract.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        // SAFETY: the caller's layout is passed through.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the pointer and layout come from `alloc` above.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        // SAFETY: the pointer and layout come from `alloc` above.
        unsafe { System.realloc(pointer, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

#[test]
fn pose_history_does_not_allocate() {
    let before = allocations();
    let mut history = PoseHistory::new();
    for step in 0..200i64 {
        let time_ns = step * 10 * MS;
        #[expect(clippy::cast_precision_loss, reason = "small step index")]
        let yaw = FRAC_PI_2 * step as f32 * 0.01;
        let pose = Pose {
            orientation: Quat::from_rotation_y(yaw).to_array(),
            position: [0.0, 1.6, 0.0],
        };
        let motion = if step % 3 == 0 {
            Motion::still(pose)
        } else {
            Motion {
                pose,
                linear_velocity: Some([0.5, 0.0, 0.0]),
                angular_velocity: Some([0.0, FRAC_PI_2, 0.0]),
            }
        };
        assert!(history.push(time_ns, &motion));
        let _ = history.predict(time_ns + 20 * MS);
        if step > 2 {
            let _ = history.predict(time_ns - 5 * MS);
        }
    }
    assert_eq!(
        allocations(),
        before,
        "PoseHistory allocated on the heap during push/predict"
    );
}

#[test]
fn frame_pacer_does_not_allocate() {
    let before = allocations();
    let mut pacer = FramePacer::new();
    pacer.set_stream_rate(90_000);
    for step in 0..300i64 {
        let now_ns = step * PERIOD_NS;
        let jitter = ((step * 37) % 11) * 100_000;
        let _ = pacer.set_headset_timing(
            HeadsetTiming {
                display_ns: now_ns + 20 * MS,
                period_ns: PERIOD_NS,
                latch_ns: now_ns + 18 * MS + jitter,
            },
            now_ns,
        );
        let sent = SentFrame {
            commit_ns: now_ns,
            display_ns: now_ns + 20 * MS,
            keyframe: step % 60 == 0,
        };
        let pipeline = 5 * MS + ((step * 53) % 40) * 100_000;
        pacer.record_decoded(Eye::Left, sent, now_ns + pipeline - 200_000);
        if step % 25 != 0 {
            pacer.record_decoded(Eye::Right, sent, now_ns + pipeline);
        }
        let _ = pacer.predict(now_ns);
    }
    assert_eq!(
        allocations(),
        before,
        "FramePacer allocated on the heap during timing/decode/predict"
    );
}
