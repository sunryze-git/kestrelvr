//! Internal benchmark harnesses exposed solely for `benches/decode.rs`.

use std::fmt;

pub use crate::convert::PlanarSource;
use crate::mediacodec::Machine as MediaCodecMachine;
use crate::mediacodec::fake::FakeDevice as MediaCodecFake;
#[cfg(all(feature = "v4l2", target_os = "linux"))]
use crate::v4l2::{Machine as V4l2Machine, V4l2Options, fake::FakeDevice as V4l2Fake};
use crate::{AccessUnit, Codec, DecodedFrame, Nv12Planes, P010Planes};

/// Exposed `h265_sps::visible_size` for benchmarks.
#[must_use]
pub fn h265_sps_visible_size(data: &[u8]) -> Option<(u32, u32)> {
    crate::h265_sps::visible_size(data)
}

/// Exposed planar YUV420P to NV12 conversion for benchmarks.
pub fn fill_nv12_from_yuv420p(src: &PlanarSource<'_>, planes: &mut Nv12Planes) {
    crate::convert::fill_nv12_from_yuv420p(src, planes);
}

/// Exposed planar YUV420P10LE to P010 conversion for benchmarks.
pub fn fill_p010_from_yuv420p10le(src: &PlanarSource<'_>, planes: &mut P010Planes) {
    crate::convert::fill_p010_from_yuv420p10le(src, planes);
}

/// Reusable fake `MediaCodec` state machine benchmark harness.
///
/// Decoded frames are dropped internally so dummy hardware buffer handles never
/// escape the crate.
pub struct MediaCodecHarness {
    machine: MediaCodecMachine<MediaCodecFake>,
    output: Vec<DecodedFrame>,
    next_id: u64,
}

impl fmt::Debug for MediaCodecHarness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaCodecHarness")
            .field("next_id", &self.next_id)
            .finish_non_exhaustive()
    }
}

impl MediaCodecHarness {
    /// Creates a fake `MediaCodec` harness primed with a keyframe.
    ///
    /// # Panics
    ///
    /// Panics if the fake device fails to decode the initial keyframe.
    #[must_use]
    pub fn new(hold: usize) -> Self {
        let device = MediaCodecFake {
            hold,
            ..MediaCodecFake::default()
        };
        let mut machine = MediaCodecMachine::new(device, Codec::H265);
        let idr = [0, 0, 0, 1, 19 << 1, 1, 0xaa];
        let mut output = Vec::with_capacity(4);
        let unit = AccessUnit {
            frame_id: 1,
            timestamp_us: 11_111,
            data: &idr,
        };
        machine
            .decode(&unit, &mut output)
            .expect("fake keyframe decodes");
        output.clear();
        Self {
            machine,
            output,
            next_id: 2,
        }
    }

    /// Decodes one access unit and drops the resulting frame(s) immediately,
    /// returning the count of decoded pictures.
    ///
    /// # Panics
    ///
    /// Panics if the fake state machine returns an error.
    pub fn step(&mut self, data: &[u8]) -> usize {
        let frame_id = self.next_id;
        self.next_id += 1;
        let unit = AccessUnit {
            frame_id,
            timestamp_us: frame_id * 8_333,
            data,
        };
        self.output.clear();
        self.machine.device.queued_pts.clear();
        self.machine
            .decode(&unit, &mut self.output)
            .expect("fake mediacodec step decodes");
        let count = self.output.len();
        self.output.clear();
        count
    }

    /// Polls for asynchronously finished pictures when `hold > 0`.
    ///
    /// # Panics
    ///
    /// Panics if the fake state machine returns an error.
    pub fn release_and_poll(&mut self) -> usize {
        let saved_hold = self.machine.device.hold;
        self.machine.device.hold = 0;
        self.output.clear();
        self.machine
            .poll(&mut self.output)
            .expect("fake mediacodec poll");
        let count = self.output.len();
        self.output.clear();
        self.machine.device.hold = saved_hold;
        count
    }
}

/// Reusable fake V4L2 state machine benchmark harness.
#[cfg(all(feature = "v4l2", target_os = "linux"))]
pub struct V4l2Harness {
    machine: V4l2Machine<V4l2Fake>,
    output: Vec<DecodedFrame>,
    next_id: u64,
}

#[cfg(all(feature = "v4l2", target_os = "linux"))]
impl fmt::Debug for V4l2Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("V4l2Harness")
            .field("next_id", &self.next_id)
            .finish_non_exhaustive()
    }
}

#[cfg(all(feature = "v4l2", target_os = "linux"))]
impl V4l2Harness {
    /// Creates a fake V4L2 harness primed with a keyframe.
    ///
    /// # Panics
    ///
    /// Panics if the fake device fails to initialize or decode the initial
    /// keyframe.
    #[must_use]
    pub fn new(hold: usize) -> Self {
        let device = V4l2Fake {
            hold,
            ..V4l2Fake::default()
        };
        let mut machine =
            V4l2Machine::new(device, Codec::H265, &V4l2Options::default()).expect("fake v4l2 init");
        let idr = [0, 0, 0, 1, 19 << 1, 1, 0xaa];
        let mut output = Vec::with_capacity(4);
        let unit = AccessUnit {
            frame_id: 1,
            timestamp_us: 11_111,
            data: &idr,
        };
        machine
            .decode(&unit, &mut output)
            .expect("fake v4l2 keyframe decodes");
        output.clear();
        machine.requeue_released();
        Self {
            machine,
            output,
            next_id: 2,
        }
    }

    /// Decodes one access unit, drops and requeues its buffer, and returns the
    /// number of decoded pictures.
    ///
    /// # Panics
    ///
    /// Panics if the fake state machine returns an error.
    pub fn step(&mut self, data: &[u8]) -> usize {
        let frame_id = self.next_id;
        self.next_id += 1;
        let unit = AccessUnit {
            frame_id,
            timestamp_us: frame_id * 8_333,
            data,
        };
        self.output.clear();
        self.machine
            .decode(&unit, &mut self.output)
            .expect("fake v4l2 step decodes");
        let count = self.output.len();
        self.output.clear();
        self.machine.requeue_released();
        count
    }

    /// Releases held pictures and polls them out.
    ///
    /// # Panics
    ///
    /// Panics if the fake state machine returns an error.
    pub fn release_and_poll(&mut self) -> usize {
        let saved_hold = self.machine.device.hold;
        self.machine.device.release_held();
        self.output.clear();
        self.machine.poll(&mut self.output).expect("fake v4l2 poll");
        let count = self.output.len();
        self.output.clear();
        self.machine.requeue_released();
        self.machine.device.hold = saved_hold;
        count
    }
}
