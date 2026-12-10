//! Hot wire encode and decode paths run per datagram or per frame and must
//! not allocate when writing into a pre-sized buffer.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::num::NonZeroI64;

use kestrel_proto::control::{
    AlphaFormat, BitrateMode, ControlMessage, GazeOffset, Settings, Thousandths,
};
use kestrel_proto::datagram::{AudioHeader, Header, PacketHeader, ShardHeader, StreamId, TAG_LEN};
use kestrel_proto::feedback::{self, DisplayTiming, FeedbackRecord, FrameTimes};
use kestrel_proto::frame::{Axis, Foveation, FrameFlags, FrameMetadata, FramePayload};
use kestrel_proto::input::{
    self, Buttons, ControllerInput, ControllerPose, EyeGaze, HeadPose, InputRecord,
};
use kestrel_proto::{Fov, Hand, Pose, PoseFlags, Velocity, ViewSize};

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
fn datagram_headers_do_not_allocate() {
    let shard = ShardHeader {
        stream: StreamId::VIDEO_LEFT,
        counter: 42,
        frame_index: 7,
        block_index: 0,
        shard_index: 3,
        data_shards: 84,
        parity_shards: 9,
        send_time_us: 12_345,
    };
    let audio = AudioHeader {
        stream: StreamId::AUDIO_OUTPUT,
        counter: 43,
        sequence: 100,
        timestamp: 48_000,
    };
    let packet = PacketHeader {
        stream: StreamId::INPUT,
        counter: 44,
    };

    let mut out = Vec::with_capacity(64);
    let mut datagram = Vec::with_capacity(64);

    let before = allocations();
    for _ in 0..100 {
        out.clear();
        shard.encode(&mut out);
        datagram.clear();
        datagram.extend_from_slice(&out);
        datagram.extend_from_slice(&[0; TAG_LEN]);
        let (decoded, len) = Header::decode(&datagram).expect("valid shard");
        assert_eq!(decoded, Header::Media(shard));
        assert_eq!(len, usize::from(ShardHeader::LEN));

        out.clear();
        audio.encode(&mut out);
        datagram.clear();
        datagram.extend_from_slice(&out);
        datagram.extend_from_slice(&[0; TAG_LEN]);
        let (decoded, len) = Header::decode(&datagram).expect("valid audio");
        assert_eq!(decoded, Header::Audio(audio));
        assert_eq!(len, usize::from(AudioHeader::LEN));

        out.clear();
        packet.encode(&mut out);
        datagram.clear();
        datagram.extend_from_slice(&out);
        datagram.extend_from_slice(&[0; TAG_LEN]);
        let (decoded, len) = Header::decode(&datagram).expect("valid packet");
        assert_eq!(decoded, Header::Message(packet));
        assert_eq!(len, usize::from(PacketHeader::LEN));
    }
    assert_eq!(
        allocations(),
        before,
        "datagram header encode/decode allocated"
    );
}

#[test]
fn frame_payload_and_settings_do_not_allocate() {
    let bitstream = [0x5au8; 64];
    let payload = FramePayload {
        block_count: 1,
        metadata: FrameMetadata {
            display_time: 123_456_789,
            view_pose: Pose::default(),
            fov: Fov::default(),
            flags: FrameFlags::KEYFRAME,
            reference: Some(11),
            foveation: Some(Foveation {
                x: Axis {
                    center: 0.5,
                    scale: 0.7,
                    fovea: 0.2,
                },
                y: Axis {
                    center: 0.5,
                    scale: 0.7,
                    fovea: 0.2,
                },
            }),
        },
        bitstream: &bitstream,
    };
    let mut frame_buf = Vec::with_capacity(payload.encoded_len());

    let settings = ControlMessage::Settings(Settings {
        view_size: Some(ViewSize {
            width: 2064,
            height: 2208,
        }),
        refresh_millihertz: Some(90_000),
        bitrate_bps: Some(150_000_000),
        bitrate_mode: Some(BitrateMode::Adaptive),
        microphone: Some(true),
        min_bitrate_bps: Some(30_000_000),
        pacing: Some(Thousandths(600)),
        min_parity: Some(Thousandths(50)),
        max_parity: Some(Thousandths(250)),
        foveation: Some(Thousandths(700)),
        fovea: Some(Thousandths(200)),
        fixed_gaze: Some(GazeOffset { right: 0, up: -20 }),
        alpha: Some(AlphaFormat {
            scale: 2,
            picture_height: 1766,
        }),
        ..Settings::default()
    });
    let mut settings_buf = Vec::with_capacity(256);
    settings.encode_inner(&mut settings_buf).expect("encodes");

    let before = allocations();
    for _ in 0..50 {
        frame_buf.clear();
        payload.encode(&mut frame_buf).expect("encodes");
        let decoded = FramePayload::decode(&frame_buf).expect("decodes");
        assert_eq!(decoded, payload);

        let decoded_settings = ControlMessage::decode_inner(&settings_buf).expect("decodes");
        assert_eq!(
            decoded_settings,
            kestrel_proto::control::Received::Message(settings.clone())
        );
    }
    assert_eq!(
        allocations(),
        before,
        "frame payload or settings TLV decode allocated"
    );
}

#[test]
fn input_and_fixed_feedback_do_not_allocate() {
    let input_records = [
        InputRecord::HeadPose(HeadPose {
            time: 100,
            flags: PoseFlags::ORIENTATION_VALID | PoseFlags::POSITION_VALID,
            pose: Pose::default(),
            velocity: Velocity::default(),
        }),
        InputRecord::ControllerPose(ControllerPose {
            time: 100,
            hand: Hand::Left,
            flags: PoseFlags::ORIENTATION_VALID,
            grip: Pose::default(),
            aim: Pose::default(),
            velocity: Velocity::default(),
        }),
        InputRecord::ControllerInput(ControllerInput {
            time: 100,
            hand: Hand::Right,
            buttons: Buttons::PRIMARY_CLICK,
            trigger: 0.5,
            squeeze: 0.25,
            thumbstick: [0.1, -0.1],
        }),
        InputRecord::EyeGaze(EyeGaze {
            time: 100,
            flags: PoseFlags::ORIENTATION_VALID | PoseFlags::ORIENTATION_TRACKED,
            direction: [0.0, 0.0, -1.0],
        }),
    ];
    let mut input_buf = Vec::with_capacity(512);

    let feedback_records = [
        FeedbackRecord::FrameTimes(FrameTimes {
            stream: StreamId::VIDEO_LEFT,
            frame_index: 7,
            first_shard_received: NonZeroI64::new(10),
            reassembled: NonZeroI64::new(20),
            decode_start: NonZeroI64::new(30),
            decode_end: NonZeroI64::new(40),
            composited: NonZeroI64::new(50),
            displayed: NonZeroI64::new(60),
        }),
        FeedbackRecord::DisplayTiming(DisplayTiming {
            predicted_display_time: 11_111_111,
            predicted_display_period_ns: 11_111_111,
            latch_time: 9_000_000,
        }),
    ];
    let mut feedback_buf = Vec::with_capacity(256);

    let before = allocations();
    for _ in 0..50 {
        input_buf.clear();
        for record in &input_records {
            record.encode(&mut input_buf).expect("encodes");
        }
        let mut seen = 0usize;
        for record in input::decode(&input_buf) {
            assert!(record.is_ok());
            seen += 1;
        }
        assert_eq!(seen, input_records.len());

        feedback_buf.clear();
        for record in &feedback_records {
            record.encode(&mut feedback_buf).expect("encodes");
        }
        let mut fb_seen = 0usize;
        for record in feedback::decode(&feedback_buf) {
            assert!(record.is_ok());
            fb_seen += 1;
        }
        assert_eq!(fb_seen, feedback_records.len());
    }
    assert_eq!(
        allocations(),
        before,
        "input or fixed feedback encode/decode allocated"
    );
}
