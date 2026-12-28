#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use super::capture::RENDERER_FRAMES;
use super::device::{CaptureFormat, PIX_FMT_NV12};
use super::fake::{
    CORRUPT, EXTRA_FAILED_PICTURE, FAILED_WITHOUT_TIMESTAMP, FakeDevice, NO_PICTURE,
    OUTPUT_BUFFER_SIZE, nv12,
};
use super::*;
use crate::{DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_NV12, DRM_FORMAT_P010, Dmabuf, FrameStorage};

const IDR: [u8; 7] = [0, 0, 0, 1, 19 << 1, 1, 0xaa];
const TRAIL: [u8; 7] = [0, 0, 0, 1, 1 << 1, 1, 0xaa];
const Q08C: u32 = u32::from_le_bytes(*b"Q08C");
const Q10C: u32 = u32::from_le_bytes(*b"Q10C");
const NOTHING: [u64; 0] = [];

fn machine(device: FakeDevice) -> Machine<FakeDevice> {
    Machine::new(device, Codec::H265, &V4l2Options::default()).unwrap()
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

fn dmabuf(frame: &DecodedFrame) -> &Dmabuf {
    match &frame.storage {
        FrameStorage::Dmabuf(dmabuf) => dmabuf,
        other => panic!("expected a dmabuf, got {other:?}"),
    }
}

#[test]
fn setup_streams_output_and_asks_for_no_display_delay() {
    let machine = machine(FakeDevice::default());
    assert_eq!(machine.device.output_format, Some(PIX_FMT_HEVC));
    assert!(machine.device.display_delay_set);
    assert!(machine.device.output_streaming);
    assert!(machine.capture.is_none());
}

#[test]
fn a_device_without_display_delay_control_still_opens() {
    let machine = machine(FakeDevice {
        accepts_display_delay: false,
        ..FakeDevice::default()
    });
    assert!(!machine.device.display_delay_set);
}

#[test]
fn input_before_the_first_keyframe_is_discarded() {
    let mut machine = machine(FakeDevice::default());
    assert_eq!(decode(&mut machine, 1, &TRAIL), NOTHING);
    assert_eq!(machine.pictures.pending(), 0);
    assert_eq!(machine.free_output.len(), OUTPUT_BUFFERS as usize);
}

#[test]
fn keyframe_configures_capture_and_returns_a_dmabuf() {
    let mut machine = machine(FakeDevice::default());
    let mut output = Vec::new();
    machine.decode(&unit(7, &IDR), &mut output).unwrap();
    assert_eq!(ids(&output), [7]);
    let frame = &output[0];
    assert_eq!(frame.timestamp_us, 7 * 11_111);
    assert_eq!((frame.width, frame.height), (1832, 1920));
    assert!(frame.decode_end >= frame.decode_start);
    let dmabuf = dmabuf(frame);
    assert_eq!(dmabuf.fourcc, DRM_FORMAT_NV12);
    assert_eq!(dmabuf.modifier, DRM_FORMAT_MOD_LINEAR);
    // Stride 1920 (1832 rounded up to 128), chroma after 1920 coded rows.
    let layout: Vec<(u32, u32)> = dmabuf
        .planes
        .iter()
        .map(|plane| (plane.offset, plane.stride))
        .collect();
    assert_eq!(layout, [(0, 1920), (1920 * 1920, 1920)]);
    assert_eq!(machine.device.capture_requests, [4 + RENDERER_FRAMES]);
}

#[test]
fn the_sps_crop_wins_over_a_coded_size_reported_as_visible() {
    let mut machine = machine(FakeDevice {
        format: nv12(2168, 2168),
        visible: (2168, 2176),
        capture_length: 2176 * 2176 * 3 / 2,
        ..FakeDevice::default()
    });
    let mut keyframe = vec![0, 0, 0, 1];
    keyframe.extend_from_slice(&crate::h265_sps::tests::CROPPED_SPS);
    keyframe.extend_from_slice(&IDR);
    let mut output = Vec::new();
    machine.decode(&unit(1, &keyframe), &mut output).unwrap();
    assert_eq!((output[0].width, output[0].height), (2164, 2162));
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
}

fn held_buffers(machine: &Machine<FakeDevice>) -> usize {
    machine.device.capture_count.unwrap() - machine.device.queued_capture()
}

#[test]
fn dropped_frames_return_their_buffer() {
    let mut machine = machine(FakeDevice::default());
    let mut output = Vec::new();
    machine.decode(&unit(1, &IDR), &mut output).unwrap();
    let queued = machine.device.queued_capture();
    drop(output);
    machine.requeue_released();
    assert_eq!(machine.device.queued_capture(), queued + 1);
    assert_eq!(held_buffers(&machine), 0);
}

#[test]
fn held_frames_keep_their_buffer_while_newer_ones_come_out() {
    let mut machine = machine(FakeDevice::default());
    let mut held = Vec::new();
    machine.decode(&unit(1, &IDR), &mut held).unwrap();
    machine.decode(&unit(2, &TRAIL), &mut held).unwrap();
    machine.decode(&unit(3, &TRAIL), &mut held).unwrap();
    // Held buffers must stay out of the driver's queue even after it cycles
    // through all the remaining buffers.
    for frame_id in 4..100 {
        assert_eq!(decode(&mut machine, frame_id, &TRAIL), [frame_id]);
    }
    machine.requeue_released();
    assert_eq!(held_buffers(&machine), 3);
    assert!(
        machine
            .device
            .capture_queued
            .iter()
            .all(|&index| index >= 3)
    );

    drop(held);
    machine.requeue_released();
    assert_eq!(held_buffers(&machine), 0);
    assert_eq!(
        machine.device.queued_capture(),
        4 + RENDERER_FRAMES as usize
    );
}

#[test]
fn decoding_continues_while_the_renderer_holds_its_budget() {
    let mut machine = machine(FakeDevice::default());
    let mut held = Vec::new();
    machine.decode(&unit(1, &IDR), &mut held).unwrap();
    for frame_id in 2..=u64::from(RENDERER_FRAMES) {
        machine.decode(&unit(frame_id, &TRAIL), &mut held).unwrap();
    }
    assert_eq!(held.len(), RENDERER_FRAMES as usize);
    for frame_id in 100..110 {
        assert_eq!(decode(&mut machine, frame_id, &TRAIL), [frame_id]);
    }
}

#[test]
fn buffers_sharing_an_inode_are_refused() {
    let device = FakeDevice {
        shared_inode: true,
        ..FakeDevice::default()
    };
    let mut machine = machine(device);
    let mut output = Vec::new();
    let error = machine.decode(&unit(1, &IDR), &mut output).unwrap_err();
    assert!(
        matches!(&error, DecodeError::Backend(message) if message.contains("same inode")),
        "{error:?}"
    );
}

#[test]
fn corrupt_picture_asks_for_a_keyframe_once() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &IDR);
    let mut output = Vec::new();
    let error = machine
        .decode(&unit(2, &with_marker(CORRUPT)), &mut output)
        .unwrap_err();
    assert!(matches!(
        error,
        DecodeError::NeedKeyframe { frame_id: 2, .. }
    ));
    assert_eq!(ids(&output), NOTHING);
    assert_eq!(decode(&mut machine, 3, &TRAIL), NOTHING);
    assert_eq!(decode(&mut machine, 4, &TRAIL), NOTHING);
    assert_eq!(decode(&mut machine, 5, &IDR), [5]);
    assert_eq!(decode(&mut machine, 6, &TRAIL), [6]);
}

#[test]
fn missing_picture_asks_for_a_keyframe() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &IDR);
    // The picture is not out within the wait, so nothing is known yet.
    assert_eq!(decode(&mut machine, 2, &with_marker(NO_PICTURE)), NOTHING);
    let mut output = Vec::new();
    let error = machine.decode(&unit(3, &TRAIL), &mut output).unwrap_err();
    assert!(matches!(
        error,
        DecodeError::NeedKeyframe { frame_id: 2, .. }
    ));
    assert_eq!(ids(&output), NOTHING, "frame 3 is dropped with the rest");
    assert_eq!(decode(&mut machine, 4, &IDR), [4]);
}

#[test]
fn empty_access_unit_asks_for_a_keyframe() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &IDR);
    let error = machine.decode(&unit(2, &[]), &mut Vec::new()).unwrap_err();
    assert!(matches!(
        error,
        DecodeError::NeedKeyframe { frame_id: 2, .. }
    ));
}

#[test]
fn oversized_access_unit_is_a_backend_error() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &IDR);
    let mut data = TRAIL.to_vec();
    data.resize(OUTPUT_BUFFER_SIZE + 1, 0);
    let error = machine
        .decode(&unit(2, &data), &mut Vec::new())
        .unwrap_err();
    assert!(matches!(error, DecodeError::Backend(_)), "{error}");
    assert_eq!(decode(&mut machine, 3, &TRAIL), [3]);
}

#[test]
fn held_pictures_come_out_on_later_calls() {
    let mut machine = machine(FakeDevice {
        hold: 1,
        ..FakeDevice::default()
    });
    assert_eq!(decode(&mut machine, 1, &IDR), NOTHING);
    assert_eq!(decode(&mut machine, 2, &TRAIL), [1]);
    // Once learned, the hold costs no wait for a picture that is not coming.
    let idle_waits = machine.device.idle_waits;
    assert_eq!(decode(&mut machine, 3, &TRAIL), [2]);
    assert_eq!(decode(&mut machine, 4, &TRAIL), [3]);
    assert_eq!(machine.device.idle_waits, idle_waits);
}

#[test]
fn a_late_picture_does_not_stop_the_wait_for_later_ones() {
    let mut machine = machine(FakeDevice {
        hold: 1,
        ..FakeDevice::default()
    });
    decode(&mut machine, 1, &IDR);
    assert_eq!(decode(&mut machine, 2, &TRAIL), [1]);
    machine.device.hold = 0;
    // Frame 2 comes out at the start of the call; frame 3 within its wait.
    assert_eq!(decode(&mut machine, 3, &TRAIL), [2, 3]);
    assert_eq!(decode(&mut machine, 4, &TRAIL), [4]);
}

#[test]
fn flush_drains_held_pictures_and_waits_for_a_keyframe() {
    let mut machine = machine(FakeDevice {
        hold: 2,
        ..FakeDevice::default()
    });
    decode(&mut machine, 1, &IDR);
    decode(&mut machine, 2, &TRAIL);
    let mut output = Vec::new();
    machine.flush(&mut output).unwrap();
    assert_eq!(ids(&output), [1, 2]);
    assert_eq!(machine.device.commands, [Command::Stop, Command::Start]);

    assert_eq!(decode(&mut machine, 3, &TRAIL), NOTHING);
    decode(&mut machine, 4, &IDR);
    decode(&mut machine, 5, &TRAIL);
    let mut output = Vec::new();
    machine.flush(&mut output).unwrap();
    assert_eq!(ids(&output), [4, 5]);
}

#[test]
fn flush_before_any_picture_restarts_the_input() {
    let mut machine = machine(FakeDevice::default());
    decode(&mut machine, 1, &TRAIL);
    machine.flush(&mut Vec::new()).unwrap();
    assert_eq!(machine.device.commands, []);
    assert_eq!(decode(&mut machine, 2, &IDR), [2]);
}

#[test]
fn resolution_change_rebuilds_the_capture_queue() {
    let mut machine = machine(FakeDevice::default());
    let mut old_frames = Vec::new();
    machine.decode(&unit(1, &IDR), &mut old_frames).unwrap();
    decode(&mut machine, 2, &TRAIL);
    machine
        .device
        .change_resolution_at_next_keyframe(nv12(2160, 2160), (2160, 2160));

    let mut output = Vec::new();
    machine.decode(&unit(3, &IDR), &mut output).unwrap();
    assert_eq!(ids(&output), [3]);
    assert_eq!((output[0].width, output[0].height), (2160, 2160));
    let dmabuf = dmabuf(&output[0]);
    assert_eq!(dmabuf.planes[0].stride, 2176);
    assert_eq!(dmabuf.planes[1].offset, 2176 * 2176);
    assert_eq!(machine.device.capture_requests.len(), 2);

    // A frame from the old queue is not requeued into the new one.
    let queued = machine.device.queued_capture();
    drop(old_frames);
    machine.requeue_released();
    assert_eq!(machine.device.queued_capture(), queued);
    assert_eq!(decode(&mut machine, 4, &TRAIL), [4]);
}

#[test]
fn flush_drains_when_the_last_buffer_rebuilds_capture() {
    let mut machine = machine(FakeDevice {
        hold: 1,
        ..FakeDevice::default()
    });
    decode(&mut machine, 1, &IDR);
    machine
        .device
        .change_resolution_at_next_keyframe(nv12(2160, 2160), (2160, 2160));
    // The new keyframe is still queued when the flush starts.
    let index = machine.free_output.pop().unwrap();
    machine.device.output_buffers[index][..IDR.len()].copy_from_slice(&IDR);
    machine.device.queue_output(index, IDR.len(), 2).unwrap();
    machine.flush(&mut Vec::new()).unwrap();
    assert_eq!(machine.device.capture_requests.len(), 2);
}

#[test]
fn other_capture_formats_switch_to_nv12() {
    let mut machine = machine(FakeDevice {
        format: CaptureFormat {
            fourcc: Q08C,
            ..nv12(1832, 1920)
        },
        offered: vec![Q08C, PIX_FMT_NV12],
        ..FakeDevice::default()
    });
    let mut output = Vec::new();
    machine.decode(&unit(1, &IDR), &mut output).unwrap();
    assert_eq!(dmabuf(&output[0]).fourcc, DRM_FORMAT_NV12);
}

#[test]
fn no_usable_capture_format_is_a_backend_error() {
    let mut machine = machine(FakeDevice {
        format: CaptureFormat {
            fourcc: Q08C,
            ..nv12(1832, 1920)
        },
        offered: vec![Q08C],
        ..FakeDevice::default()
    });
    let error = machine.decode(&unit(1, &IDR), &mut Vec::new()).unwrap_err();
    assert!(error.to_string().contains("Q08C"), "{error}");
}

#[test]
fn p010_is_used_when_the_driver_picks_it() {
    let mut machine = machine(FakeDevice {
        format: CaptureFormat {
            fourcc: PIX_FMT_P010,
            bytes_per_line: 3840,
            ..nv12(1832, 1920)
        },
        capture_length: 3840 * 1920 * 3 / 2,
        ..FakeDevice::default()
    });
    let mut output = Vec::new();
    machine.decode(&unit(1, &IDR), &mut output).unwrap();
    let dmabuf = dmabuf(&output[0]);
    assert_eq!(dmabuf.fourcc, DRM_FORMAT_P010);
    assert_eq!(dmabuf.planes[1].offset, 3840 * 1920);
}

#[test]
fn p010_is_used_when_the_driver_refuses_nv12() {
    let mut machine = machine(FakeDevice {
        format: CaptureFormat {
            fourcc: Q10C,
            bytes_per_line: 3840,
            ..nv12(1832, 1920)
        },
        offered: vec![PIX_FMT_NV12, Q10C, PIX_FMT_P010],
        refused: vec![PIX_FMT_NV12],
        capture_length: 3840 * 1920 * 3 / 2,
        ..FakeDevice::default()
    });
    let mut output = Vec::new();
    machine.decode(&unit(1, &IDR), &mut output).unwrap();
    assert_eq!(dmabuf(&output[0]).fourcc, DRM_FORMAT_P010);
}

fn main_10_machine(device: FakeDevice) -> Machine<FakeDevice> {
    Machine::new(device, Codec::H265Main10, &V4l2Options::default()).unwrap()
}

#[test]
fn main_10_asks_for_p010_where_the_driver_proposes_nv12() {
    let mut machine = main_10_machine(FakeDevice {
        offered: vec![PIX_FMT_NV12, PIX_FMT_P010],
        capture_length: 3840 * 1920 * 3 / 2,
        ..FakeDevice::default()
    });
    let mut output = Vec::new();
    machine.decode(&unit(1, &IDR), &mut output).unwrap();
    assert_eq!(dmabuf(&output[0]).fourcc, DRM_FORMAT_P010);
}

#[test]
fn main_10_in_nv12_is_a_backend_error() {
    for offered in [vec![PIX_FMT_NV12], vec![PIX_FMT_NV12, PIX_FMT_P010]] {
        let mut machine = main_10_machine(FakeDevice {
            offered,
            refused: vec![PIX_FMT_P010],
            ..FakeDevice::default()
        });
        let error = machine.decode(&unit(1, &IDR), &mut Vec::new()).unwrap_err();
        assert!(
            matches!(&error, DecodeError::Backend(reason) if reason.contains("NV12 pictures for H.265 Main 10")),
            "{error}"
        );
    }
}

#[test]
fn main_10_needs_the_profile_and_p010_output() {
    let check = |lists_main_10, offered: &[u32]| {
        let mut device = FakeDevice {
            lists_main_10,
            offered: offered.to_vec(),
            ..FakeDevice::default()
        };
        let supported = decodes(&mut device, Codec::H265Main10, &V4l2Options::default()).unwrap();
        assert_eq!(device.output_format, Some(PIX_FMT_HEVC));
        supported
    };
    assert!(check(true, &[PIX_FMT_NV12, Q10C, PIX_FMT_P010]));
    assert!(!check(false, &[PIX_FMT_NV12, PIX_FMT_P010]));
    assert!(!check(true, &[PIX_FMT_NV12, Q10C]));
}

/// Temporal delimiter, sequence header and a shown key frame.
const AV1_KEY: [u8; 10] = [0x12, 0x00, 0x0a, 0x02, 0x00, 0x00, 0x32, 0x02, 0x10, 0xaa];
/// Temporal delimiter and a shown inter frame.
const AV1_INTER: [u8; 6] = [0x12, 0x00, 0x32, 0x02, 0x30, 0xaa];

fn av1_machine(codec: Codec, device: FakeDevice) -> Machine<FakeDevice> {
    Machine::new(device, codec, &V4l2Options::default()).unwrap()
}

#[test]
fn first_av1_keyframe_is_decoded_twice_and_shown_once() {
    let mut machine = av1_machine(Codec::Av1, FakeDevice::default());
    assert_eq!(machine.device.output_format, Some(PIX_FMT_AV1));
    assert_eq!(decode(&mut machine, 0, &AV1_KEY), [0]);
    assert_eq!(machine.pictures.next_sequence(), 3);
    let held = 1;
    assert_eq!(
        machine.device.queued_capture(),
        machine.device.capture_count.unwrap() - held
    );
    assert_eq!(decode(&mut machine, 1, &AV1_INTER), [1]);
    assert_eq!(decode(&mut machine, 2, &AV1_KEY), [2]);
    assert_eq!(machine.pictures.next_sequence(), 5);
}

#[test]
fn an_empty_last_buffer_does_not_consume_the_av1_keyframe_at_the_new_size() {
    let mut machine = av1_machine(Codec::Av1, FakeDevice::default());
    assert_eq!(decode(&mut machine, 0, &AV1_KEY), [0]);
    machine
        .device
        .change_resolution_at_next_keyframe(nv12(1280, 720), (1280, 720));

    let mut output = Vec::new();
    machine.decode(&unit(1, &AV1_KEY), &mut output).unwrap();
    assert_eq!(ids(&output), [1]);
    assert_eq!((output[0].width, output[0].height), (1280, 720));
    assert_eq!(decode(&mut machine, 2, &AV1_INTER), [2]);
}

#[test]
fn a_failed_priming_picture_is_not_an_error() {
    let mut machine = av1_machine(
        Codec::Av1,
        FakeDevice {
            fail_first_picture: true,
            ..FakeDevice::default()
        },
    );
    assert_eq!(decode(&mut machine, 0, &AV1_KEY), [0]);
    assert_eq!(decode(&mut machine, 1, &AV1_INTER), [1]);
}

#[test]
fn a_failed_picture_without_its_timestamp_asks_for_a_keyframe() {
    let mut machine = machine(FakeDevice::default());
    assert_eq!(decode(&mut machine, 1, &IDR), [1]);
    let error = machine
        .decode(
            &unit(2, &with_marker(FAILED_WITHOUT_TIMESTAMP)),
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(
        matches!(error, DecodeError::NeedKeyframe { frame_id: 2, .. }),
        "{error}"
    );
    assert_eq!(decode(&mut machine, 3, &TRAIL), NOTHING);
    assert_eq!(decode(&mut machine, 4, &IDR), [4]);
}

#[test]
fn an_extra_failed_picture_beside_the_restart_keyframe_is_ignored() {
    let mut machine = machine(FakeDevice::default());
    let mut restart = IDR.to_vec();
    restart.push(EXTRA_FAILED_PICTURE);
    assert_eq!(decode(&mut machine, 1, &restart), [1]);
    assert_eq!(decode(&mut machine, 2, &TRAIL), [2]);
    // A mid-stream keyframe is not a restart.
    let error = machine
        .decode(&unit(3, &restart), &mut Vec::new())
        .unwrap_err();
    assert!(
        matches!(error, DecodeError::NeedKeyframe { frame_id: 3, .. }),
        "{error}"
    );
}

#[test]
fn av1_input_before_a_sequence_header_is_discarded() {
    let mut machine = av1_machine(Codec::Av1, FakeDevice::default());
    assert_eq!(decode(&mut machine, 0, &AV1_INTER), NOTHING);
    assert_eq!(decode(&mut machine, 1, &AV1_KEY), [1]);
}

#[test]
fn av1_ten_bit_asks_for_p010_where_the_driver_proposes_q10c() {
    let mut machine = av1_machine(
        Codec::Av1TenBit,
        FakeDevice {
            format: CaptureFormat {
                fourcc: Q10C,
                bytes_per_line: 3840,
                ..nv12(1832, 1920)
            },
            offered: vec![PIX_FMT_NV12, Q08C, PIX_FMT_P010, Q10C],
            capture_length: 3840 * 1920 * 3 / 2,
            ..FakeDevice::default()
        },
    );
    let mut output = Vec::new();
    machine.decode(&unit(0, &AV1_KEY), &mut output).unwrap();
    assert_eq!(dmabuf(&output[0]).fourcc, DRM_FORMAT_P010);
}

#[test]
fn av1_ten_bit_needs_p010_output_only() {
    let check = |offered: &[u32]| {
        let mut device = FakeDevice {
            offered: offered.to_vec(),
            ..FakeDevice::default()
        };
        let supported = decodes(&mut device, Codec::Av1TenBit, &V4l2Options::default()).unwrap();
        assert_eq!(device.output_format, Some(PIX_FMT_AV1));
        supported
    };
    assert!(check(&[PIX_FMT_NV12, Q10C, PIX_FMT_P010]));
    assert!(!check(&[PIX_FMT_NV12, Q10C]));
    let mut device = FakeDevice::default();
    assert!(decodes(&mut device, Codec::Av1, &V4l2Options::default()).unwrap());
}

#[test]
fn capture_buffers_too_small_for_the_layout_are_rejected() {
    let mut machine = machine(FakeDevice {
        capture_length: 1920 * 1920,
        ..FakeDevice::default()
    });
    let error = machine.decode(&unit(1, &IDR), &mut Vec::new()).unwrap_err();
    assert!(matches!(error, DecodeError::Backend(_)), "{error}");
}

#[test]
fn poll_returns_pictures_that_finished_after_decode_returned() {
    let mut machine = machine(FakeDevice {
        hold: 1,
        ..FakeDevice::default()
    });
    assert_eq!(decode(&mut machine, 1, &IDR), NOTHING);
    assert_eq!(decode(&mut machine, 2, &TRAIL), [1]);
    assert_eq!(machine.pictures.pending(), 1);

    // Frame 2 finishes asynchronously with no further input.
    machine.device.release_held();
    let mut output = Vec::new();
    machine.poll(&mut output).unwrap();
    assert_eq!(ids(&output), [2]);
    assert_eq!(machine.pictures.pending(), 0);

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
    assert_eq!(decode(&mut machine, 2, &with_marker(CORRUPT)), [1]);

    machine.device.release_held();
    let mut output = Vec::new();
    let error = machine.poll(&mut output).unwrap_err();
    assert!(matches!(
        error,
        DecodeError::NeedKeyframe { frame_id: 2, .. }
    ));
    assert!(output.is_empty());
    assert_eq!(machine.pictures.pending(), 0);
}

#[test]
fn a_failed_batch_returns_only_its_own_buffers() {
    let mut machine = machine(FakeDevice::default());
    let mut output = Vec::new();
    machine.decode(&unit(1, &IDR), &mut output).unwrap();
    let queued = machine.device.queued_capture();

    machine.device.hold = 3;
    for (id, data) in [
        (2, TRAIL.to_vec()),
        (3, with_marker(CORRUPT)),
        (4, TRAIL.to_vec()),
    ] {
        machine.decode(&unit(id, &data), &mut output).unwrap();
    }
    machine.device.release_held();
    let error = machine.poll(&mut output).unwrap_err();
    assert!(matches!(
        error,
        DecodeError::NeedKeyframe { frame_id: 3, .. }
    ));
    assert_eq!(ids(&output), [1]);
    assert_eq!(machine.device.queued_capture(), queued);
    assert_eq!(decode(&mut machine, 5, &TRAIL), NOTHING);
    assert_eq!(decode(&mut machine, 6, &IDR), [6]);
}

#[test]
fn releases_on_both_sides_of_a_word_boundary_are_independent() {
    let mut machine = machine(FakeDevice {
        min_buffers: 64,
        ..FakeDevice::default()
    });
    let mut held = Vec::new();
    machine.decode(&unit(0, &IDR), &mut held).unwrap();
    for id in 1..=64 {
        machine.decode(&unit(id, &TRAIL), &mut held).unwrap();
    }
    assert_eq!(held.len(), 65);
    let queued = machine.device.queued_capture();
    held.truncate(63);
    machine.requeue_released();
    assert_eq!(machine.device.queued_capture(), queued + 2);
    assert!(machine.device.capture_queued.contains(&63));
    assert!(machine.device.capture_queued.contains(&64));
    drop(held);
    machine.requeue_released();
    assert_eq!(machine.device.queued_capture(), queued + 65);
}

#[test]
fn out_of_order_frame_drops_requeue_every_capture_buffer() {
    let mut machine = machine(FakeDevice::default());
    let mut held = Vec::new();
    for frame_id in 1..=6 {
        let data = if frame_id == 1 { &IDR } else { &TRAIL };
        machine.decode(&unit(frame_id, data), &mut held).unwrap();
    }
    let total = machine.device.capture_count.unwrap();
    assert_eq!(machine.device.queued_capture(), total - 6);

    // Drop even-indexed frames out of order, requeue, then drop the rest.
    let _ = held.remove(4);
    let _ = held.remove(2);
    let _ = held.remove(0);
    machine.requeue_released();
    assert_eq!(machine.device.queued_capture(), total - 3);

    held.clear();
    machine.requeue_released();
    assert_eq!(machine.device.queued_capture(), total);
}
