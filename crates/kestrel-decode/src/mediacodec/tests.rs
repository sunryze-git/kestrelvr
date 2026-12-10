#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use super::fake::{
    EMPTY_PICTURE, FakeDevice, INPUT_BUFFER_SIZE, INPUT_BUFFERS, LOST_PICTURE, NO_PICTURE,
};
use super::*;

const IDR: [u8; 7] = [0, 0, 0, 1, 19 << 1, 1, 0xaa];
const TRAIL: [u8; 7] = [0, 0, 0, 1, 1 << 1, 1, 0xaa];
const NOTHING: [u64; 0] = [];

fn machine(device: FakeDevice) -> Machine<FakeDevice> {
    Machine::new(device, Codec::H265)
}

fn unit(frame_id: u64, data: &[u8]) -> AccessUnit<'_> {
    AccessUnit {
        frame_id,
        timestamp_us: frame_id * 11_111,
        data,
    }
}

fn with_marker(marker: u8) -> Vec<u8> {
    let mut data = TRAIL.to_vec();
    data.push(marker);
    data
}

fn ids(frames: &[DecodedFrame]) -> Vec<u64> {
    frames.iter().map(|frame| frame.frame_id).collect()
}

/// Decodes `data` as frame `frame_id` and returns the ids that came out.
fn decode(machine: &mut Machine<FakeDevice>, frame_id: u64, data: &[u8]) -> Vec<u64> {
    let mut output = Vec::new();
    machine.decode(&unit(frame_id, data), &mut output).unwrap();
    ids(&output)
}

fn need_keyframe(
    machine: &mut Machine<FakeDevice>,
    frame_id: u64,
    data: &[u8],
    expected: u64,
) -> Vec<u64> {
    let mut output = Vec::new();
    let error = machine
        .decode(&unit(frame_id, data), &mut output)
        .unwrap_err();
    assert!(
        matches!(error, DecodeError::NeedKeyframe { frame_id, .. } if frame_id == expected),
        "{error:?}"
    );
    ids(&output)
}

#[test]
fn input_before_the_first_keyframe_is_discarded() {
    let mut machine = machine(FakeDevice::default());
    assert_eq!(decode(&mut machine, 1, &TRAIL), NOTHING);
    assert_eq!(machine.device.queued_pts, NOTHING);
    assert!(machine.flight.pending.is_empty());
}

#[test]
fn keyframe_returns_a_hardware_buffer() {
    let mut machine = machine(FakeDevice::default());
    let mut output = Vec::new();
    machine.decode(&unit(7, &IDR), &mut output).unwrap();
    assert_eq!(ids(&output), [7]);
    let frame = &output[0];
    assert_eq!(frame.timestamp_us, 7 * 11_111);
    assert_eq!((frame.width, frame.height), (1680, 1760));
    assert!(frame.decode_end >= frame.decode_start);
    assert!(matches!(frame.storage, FrameStorage::HardwareBuffer(_)));
    assert!(machine.device.format_reported);
}

#[test]
fn each_access_unit_returns_its_own_frame() {
    let mut machine = machine(FakeDevice::default());
    assert_eq!(decode(&mut machine, 1, &IDR), [1]);
    for frame_id in 2..50 {
        assert_eq!(decode(&mut machine, frame_id, &TRAIL), [frame_id]);
    }
}

#[test]
fn frames_skipped_before_a_recovery_frame_are_not_missing_pictures() {
    let mut machine = machine(FakeDevice::default());
    assert_eq!(decode(&mut machine, 1, &IDR), [1]);
    assert_eq!(decode(&mut machine, 2, &TRAIL), [2]);
    // Frames 3 to 5 never reach the decoder, and frame 6 references frame 2.
    assert_eq!(decode(&mut machine, 6, &TRAIL), [6]);
    assert_eq!(decode(&mut machine, 7, &TRAIL), [7]);
    assert_eq!(machine.device.queued_pts, [1, 2, 3, 4]);
}

#[test]
fn dropped_frames_return_their_image() {
    let mut machine = machine(FakeDevice::default());
    let mut output = Vec::new();
    machine.decode(&unit(1, &IDR), &mut output).unwrap();
    assert_eq!(machine.device.acquired(), 1);
    drop(output);
    assert_eq!(machine.device.acquired(), 0);
}

#[test]
fn pictures_wait_in_the_reader_while_the_renderer_holds_every_image() {
    let mut machine = machine(FakeDevice {
        max_images: 3,
        ..FakeDevice::default()
    });
    let mut held = Vec::new();
    machine.decode(&unit(1, &IDR), &mut held).unwrap();
    machine.decode(&unit(2, &TRAIL), &mut held).unwrap();
    machine.decode(&unit(3, &TRAIL), &mut held).unwrap();
    assert_eq!(decode(&mut machine, 4, &TRAIL), NOTHING);
    assert_eq!(machine.device.reader.len(), 1);

    held.drain(..2);
    assert_eq!(decode(&mut machine, 5, &TRAIL), [4, 5]);
}

#[test]
fn missing_picture_asks_for_a_keyframe_once() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &IDR);
    // The picture is not out within the wait, so nothing is known yet.
    assert_eq!(decode(&mut machine, 2, &with_marker(NO_PICTURE)), NOTHING);
    assert_eq!(
        need_keyframe(&mut machine, 3, &TRAIL, 2),
        NOTHING,
        "frame 3 is dropped with the rest"
    );
    assert_eq!(decode(&mut machine, 4, &TRAIL), NOTHING);
    assert_eq!(decode(&mut machine, 5, &IDR), [5]);
    assert_eq!(decode(&mut machine, 6, &TRAIL), [6]);
}

#[test]
fn pictures_of_discarded_input_go_back_to_the_reader() {
    let mut machine = machine(FakeDevice {
        max_images: 1,
        ..FakeDevice::default()
    });
    let mut held = Vec::new();
    machine.decode(&unit(1, &IDR), &mut held).unwrap();
    // Frame 2's picture waits in the reader until frame 3 discards it.
    assert_eq!(decode(&mut machine, 2, &TRAIL), NOTHING);
    need_keyframe(&mut machine, 3, &[], 3);
    drop(held);
    assert_eq!(decode(&mut machine, 4, &IDR), [4]);
    assert!(machine.device.reader.is_empty());
}

#[test]
fn empty_picture_asks_for_a_keyframe() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &IDR);
    need_keyframe(&mut machine, 2, &with_marker(EMPTY_PICTURE), 2);
    assert_eq!(decode(&mut machine, 3, &IDR), [3]);
}

#[test]
fn picture_lost_before_the_reader_asks_for_a_keyframe() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &IDR);
    assert_eq!(decode(&mut machine, 2, &with_marker(LOST_PICTURE)), NOTHING);
    assert_eq!(need_keyframe(&mut machine, 3, &TRAIL, 2), NOTHING);
    assert_eq!(machine.device.acquired(), 0);
    assert_eq!(decode(&mut machine, 4, &IDR), [4]);
}

#[test]
fn empty_access_unit_asks_for_a_keyframe() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &IDR);
    need_keyframe(&mut machine, 2, &[], 2);
    assert_eq!(decode(&mut machine, 3, &TRAIL), NOTHING);
}

#[test]
fn oversized_access_unit_is_a_backend_error() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &IDR);
    let mut data = TRAIL.to_vec();
    data.resize(INPUT_BUFFER_SIZE + 1, 0);
    let error = machine
        .decode(&unit(2, &data), &mut Vec::new())
        .unwrap_err();
    assert!(matches!(error, DecodeError::Backend(_)), "{error}");
    assert_eq!(machine.device.too_large, 1);
    assert_eq!(decode(&mut machine, 3, &TRAIL), [3]);
}

#[test]
fn input_waits_for_a_free_buffer() {
    let mut machine = machine(FakeDevice {
        free_inputs: 0,
        ..FakeDevice::default()
    });
    let error = machine.decode(&unit(1, &IDR), &mut Vec::new()).unwrap_err();
    assert!(
        matches!(&error, DecodeError::Backend(message) if message.contains("input buffers")),
        "{error:?}"
    );
}

#[test]
fn held_pictures_come_out_on_later_calls() {
    let mut machine = machine(FakeDevice {
        hold: 1,
        ..FakeDevice::default()
    });
    assert_eq!(decode(&mut machine, 1, &IDR), NOTHING);
    assert_eq!(decode(&mut machine, 2, &TRAIL), [1]);
    assert_eq!(machine.flight.output_delay, 1);
    // Once learned, the hold costs no wait for a picture that is not coming.
    let started = Instant::now();
    assert_eq!(decode(&mut machine, 3, &TRAIL), [2]);
    assert!(started.elapsed() < FRAME_WAIT);
}

#[test]
fn flush_returns_held_pictures_and_waits_for_a_keyframe() {
    let mut machine = machine(FakeDevice {
        hold: 1,
        ..FakeDevice::default()
    });
    decode(&mut machine, 1, &IDR);
    let mut output = Vec::new();
    machine.flush(&mut output).unwrap();
    assert_eq!(ids(&output), [1]);
    assert_eq!(machine.device.flushes, 1);
    assert_eq!(machine.device.free_inputs, INPUT_BUFFERS);
    assert_eq!(decode(&mut machine, 2, &TRAIL), NOTHING);
    assert_eq!(decode(&mut machine, 3, &IDR), NOTHING);
    assert_eq!(decode(&mut machine, 4, &TRAIL), [3]);
}

#[test]
fn flush_with_nothing_pending_only_flushes_the_codec() {
    let mut machine = machine(FakeDevice::default());
    let mut output = Vec::new();
    machine.flush(&mut output).unwrap();
    assert!(output.is_empty());
    assert_eq!(machine.device.flushes, 1);
    assert!(machine.device.input.is_empty());
    assert_eq!(decode(&mut machine, 1, &IDR), [1]);
}

#[test]
fn poll_returns_pictures_that_finished_after_decode_returned() {
    let mut machine = machine(FakeDevice {
        hold: 1,
        ..FakeDevice::default()
    });
    assert_eq!(decode(&mut machine, 1, &IDR), NOTHING);
    assert_eq!(decode(&mut machine, 2, &TRAIL), [1]);
    assert_eq!(machine.flight.pending.len(), 1);

    // Frame 2 finishes asynchronously with no further input.
    machine.device.hold = 0;
    let mut output = Vec::new();
    machine.poll(&mut output).unwrap();
    assert_eq!(ids(&output), [2]);
    assert!(machine.flight.pending.is_empty());

    output.clear();
    machine.poll(&mut output).unwrap();
    assert!(output.is_empty());
}

#[test]
fn poll_reports_a_delayed_failure_as_need_keyframe() {
    let mut machine = machine(FakeDevice {
        hold: 1,
        ..FakeDevice::default()
    });
    assert_eq!(decode(&mut machine, 1, &IDR), NOTHING);
    assert_eq!(decode(&mut machine, 2, &with_marker(EMPTY_PICTURE)), [1]);

    machine.device.hold = 0;
    let mut output = Vec::new();
    let error = machine.poll(&mut output).unwrap_err();
    assert!(matches!(
        error,
        DecodeError::NeedKeyframe { frame_id: 2, .. }
    ));
    assert!(output.is_empty());
    assert!(machine.flight.pending.is_empty());
}

struct SpyDevice {
    inner: FakeDevice,
    waits: Vec<Duration>,
}

impl Device for SpyDevice {
    fn queue_input(&mut self, input: Input<'_>) -> Result<Queued, DeviceError> {
        self.inner.queue_input(input)
    }

    fn take_output(
        &mut self,
        timeout: Duration,
        render: &mut dyn FnMut(&OutputBuffer) -> bool,
    ) -> Result<Output, DeviceError> {
        if !timeout.is_zero() {
            self.waits.push(timeout);
        }
        self.inner.take_output(timeout, render)
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.inner.flush()
    }

    fn acquire_picture(&mut self) -> Result<Acquired, DeviceError> {
        self.inner.acquire_picture()
    }
}

#[test]
fn wait_interval_blocks_fully_before_render_and_polls_tightly_after() {
    // No picture rendered: take_output receives the full remaining frame budget
    // in one wait rather than waking every POLL_INTERVAL.
    let mut unrendered = Machine::new(
        SpyDevice {
            inner: FakeDevice::default(),
            waits: Vec::new(),
        },
        Codec::H265,
    );
    let mut output = Vec::new();
    unrendered.decode(&unit(1, &IDR), &mut output).unwrap();
    unrendered.device.waits.clear();
    output.clear();
    unrendered
        .decode(&unit(2, &with_marker(NO_PICTURE)), &mut output)
        .unwrap();
    assert_eq!(unrendered.device.waits.len(), 1);
    assert!(unrendered.device.waits[0] > POLL_INTERVAL);

    // Picture rendered but waiting in BufferQueue: first wait uses the full
    // budget to dequeue from MediaCodec, then every reader poll is capped at
    // READER_POLL_INTERVAL.
    let mut rendered = Machine::new(
        SpyDevice {
            inner: FakeDevice::default(),
            waits: Vec::new(),
        },
        Codec::H265,
    );
    output.clear();
    rendered.decode(&unit(1, &IDR), &mut output).unwrap();
    rendered.device.waits.clear();
    output.clear();
    rendered
        .decode(&unit(2, &with_marker(LOST_PICTURE)), &mut output)
        .unwrap();
    assert!(rendered.device.waits.len() > 2);
    assert!(rendered.device.waits[0] > POLL_INTERVAL);
    assert!(
        rendered.device.waits[1..]
            .iter()
            .all(|&wait| wait <= READER_POLL_INTERVAL)
    );
    assert_eq!(rendered.flight.rendered_count, 1);
}

#[test]
fn stale_picture_that_never_arrives_stops_the_tight_polling() {
    let mut machine = Machine::new(
        SpyDevice {
            inner: FakeDevice::default(),
            waits: Vec::new(),
        },
        Codec::H265,
    );
    let mut output = Vec::new();
    machine.decode(&unit(1, &IDR), &mut output).unwrap();
    machine
        .decode(&unit(2, &with_marker(LOST_PICTURE)), &mut output)
        .unwrap();
    machine.decode(&unit(3, &[]), &mut output).unwrap_err();
    machine.decode(&unit(4, &IDR), &mut output).unwrap();
    std::thread::sleep(STALE_PICTURE_TTL);
    machine.device.waits.clear();
    machine
        .decode(&unit(5, &with_marker(NO_PICTURE)), &mut output)
        .unwrap();
    assert_eq!(machine.device.waits.len(), 1);
}

#[test]
fn stale_expectation_lapses_and_restarts_from_the_latest_discard() {
    let start = Instant::now();
    let mut stale = StalePictures::default();
    assert!(!stale.is_expected(start));
    stale.add(2, start);
    stale.arrived();
    assert!(stale.is_expected(start));
    let lapsed = start + STALE_PICTURE_TTL;
    assert!(!stale.is_expected(lapsed));
    stale.add(1, lapsed);
    assert!(stale.is_expected(lapsed));
    assert_eq!(stale.count, 1);
    stale.arrived();
    assert!(!stale.is_expected(lapsed));
}
