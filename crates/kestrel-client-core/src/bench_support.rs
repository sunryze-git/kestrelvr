//! Internal benchmark harnesses exposed solely for `benches/client.rs`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use kestrel_decode::{DecodedFrame, FrameStorage, Nv12Planes};
use kestrel_proto::feedback::FrameTimes;
use kestrel_proto::frame::{FrameFlags, FrameMetadata};
use kestrel_proto::{Fov, Pose};
use kestrel_transport::Eye;

use crate::FrameTiming;
use crate::client::{choose_from_slots, select_frames};
use crate::sink::EyeFrame;
use crate::worker::{SLOT_FRAMES, Slot};

/// Exposes `client::select_frames` for benchmarks.
#[must_use]
pub fn pair_frames(
    slots: [&[i64]; 2],
    shown: [Option<i64>; 2],
    timing: &FrameTiming,
) -> [Option<usize>; 2] {
    select_frames(slots, shown, timing)
}

/// Reusable harness benchmarking `Client::choose_frames` slot locking,
/// pairing, and superseding without network or GPU overhead.
#[derive(Debug)]
pub struct SlotPairingHarness {
    slots: [Slot; 2],
    superseded: [Vec<EyeFrame>; 2],
    pool: Vec<EyeFrame>,
}

impl SlotPairingHarness {
    /// Creates a harness with pre-built `EyeFrame` shells reused across
    /// iterations so allocations inside `choose_from_slots` are isolated.
    #[must_use]
    pub fn new() -> Self {
        let mut pool = Vec::with_capacity(8);
        for index in 0u32..8 {
            let eye = if index % 2 == 0 {
                Eye::Left
            } else {
                Eye::Right
            };
            pool.push(dummy_eye_frame(eye, index, 0));
        }
        Self {
            slots: [
                Arc::new(Mutex::new(VecDeque::with_capacity(SLOT_FRAMES))),
                Arc::new(Mutex::new(VecDeque::with_capacity(SLOT_FRAMES))),
            ],
            superseded: [
                Vec::with_capacity(SLOT_FRAMES),
                Vec::with_capacity(SLOT_FRAMES),
            ],
            pool,
        }
    }

    /// Populates both slots with `per_eye` due frames (1..=4) and runs
    /// `choose_from_slots`, returning frames to the internal pool afterwards.
    ///
    /// # Panics
    ///
    /// Panics if `per_eye` exceeds 4.
    pub fn step(&mut self, per_eye: usize, timing: &FrameTiming) -> usize {
        assert!(per_eye <= 4);
        let period = timing.predicted_display_period_ns;
        let base_time =
            timing.predicted_display_time - period * i64::try_from(per_eye).unwrap_or(0);
        {
            let mut left = self.slots[0].lock().unwrap_or_else(PoisonError::into_inner);
            let mut right = self.slots[1].lock().unwrap_or_else(PoisonError::into_inner);
            for offset in 0..per_eye {
                let t = base_time + period * i64::try_from(offset + 1).unwrap_or(0);
                if let Some(mut frame) = self.pool.pop() {
                    frame.eye = Eye::Left;
                    frame.metadata.display_time = t;
                    left.push_back(frame);
                }
                if let Some(mut frame) = self.pool.pop() {
                    frame.eye = Eye::Right;
                    frame.metadata.display_time = t;
                    right.push_back(frame);
                }
            }
        }
        let shown = [Some(base_time), Some(base_time)];
        let chosen = choose_from_slots(
            [&self.slots[0], &self.slots[1]],
            shown,
            timing,
            &mut self.superseded,
        );
        let mut count = 0;
        for frame in chosen.into_iter().flatten() {
            count += 1;
            self.pool.push(frame);
        }
        for frames in &mut self.superseded {
            self.pool.append(frames);
        }
        // Drain any remaining unpaired frames back to the pool.
        for slot in &self.slots {
            let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
            self.pool.extend(guard.drain(..));
        }
        count
    }
}

impl Default for SlotPairingHarness {
    fn default() -> Self {
        Self::new()
    }
}

fn dummy_eye_frame(eye: Eye, frame_index: u32, display_time: i64) -> EyeFrame {
    let now = Instant::now();
    EyeFrame {
        eye,
        frame_index,
        metadata: FrameMetadata {
            display_time,
            view_pose: Pose::default(),
            fov: Fov::default(),
            flags: FrameFlags::empty(),
            reference: None,
            foveation: None,
        },
        decoded: DecodedFrame {
            frame_id: u64::from(frame_index),
            timestamp_us: 0,
            width: 2,
            height: 2,
            decode_start: now,
            decode_end: now,
            storage: FrameStorage::Cpu(Nv12Planes::default()),
        },
        times: FrameTimes {
            stream: eye.stream(),
            frame_index,
            first_shard_received: None,
            reassembled: None,
            decode_start: None,
            decode_end: None,
            composited: None,
            displayed: None,
        },
        generation: 1,
    }
}
