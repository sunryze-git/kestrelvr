use std::hint::black_box;
use std::num::NonZeroI64;

use criterion::{Criterion, criterion_group, criterion_main};
use kestrel_proto::control::{
    AlphaFormat, AudioSet, BitrateMode, BlendSet, Capabilities, Codec, CodecSet, ControlMessage,
    FecSet, GazeOffset, Hello, ProtocolVersion, Settings, Thousandths, TrackingSet,
};
use kestrel_proto::datagram::{AudioHeader, Header, PacketHeader, ShardHeader, StreamId, TAG_LEN};
use kestrel_proto::feedback::{
    self, DisplayTiming, FeedbackRecord, FrameTimes, LossReport, ReceiveSample,
};
use kestrel_proto::frame::{Axis, Foveation, FrameFlags, FrameMetadata, FramePayload};
use kestrel_proto::input::{
    self, Buttons, ControllerInput, ControllerPose, EyeGaze, HeadPose, InputRecord,
};
use kestrel_proto::{Fov, Hand, Pose, PoseFlags, Velocity, ViewSize};

fn bench_datagram(c: &mut Criterion) {
    let mut group = c.benchmark_group("proto_datagram");

    let shard = ShardHeader {
        stream: StreamId::VIDEO_LEFT,
        counter: 123_456,
        frame_index: 42,
        block_index: 0,
        shard_index: 12,
        data_shards: 84,
        parity_shards: 9,
        send_time_us: 9_876_543,
    };
    let mut shard_buf = Vec::with_capacity(usize::from(ShardHeader::LEN) + TAG_LEN + 1200);
    shard.encode(&mut shard_buf);
    shard_buf.resize(shard_buf.len() + 1200 + TAG_LEN, 0xab);

    let mut out = Vec::with_capacity(64);
    group.bench_function("shard_encode", |b| {
        b.iter(|| {
            out.clear();
            black_box(&shard).encode(&mut out);
            black_box(out.as_slice());
        });
    });
    group.bench_function("shard_decode", |b| {
        b.iter(|| Header::decode(black_box(&shard_buf)).expect("valid shard header"));
    });

    let audio = AudioHeader {
        stream: StreamId::AUDIO_OUTPUT,
        counter: 99_999,
        sequence: 5000,
        timestamp: 240_000,
    };
    let mut audio_buf = Vec::with_capacity(usize::from(AudioHeader::LEN) + TAG_LEN + 160);
    audio.encode(&mut audio_buf);
    audio_buf.resize(audio_buf.len() + 160 + TAG_LEN, 0xcd);

    group.bench_function("audio_encode", |b| {
        b.iter(|| {
            out.clear();
            black_box(&audio).encode(&mut out);
            black_box(out.as_slice());
        });
    });
    group.bench_function("audio_decode", |b| {
        b.iter(|| Header::decode(black_box(&audio_buf)).expect("valid audio header"));
    });

    let packet = PacketHeader {
        stream: StreamId::INPUT,
        counter: 77_777,
    };
    let mut packet_buf = Vec::with_capacity(usize::from(PacketHeader::LEN) + TAG_LEN + 128);
    packet.encode(&mut packet_buf);
    packet_buf.resize(packet_buf.len() + 128 + TAG_LEN, 0xef);

    group.bench_function("packet_encode", |b| {
        b.iter(|| {
            out.clear();
            black_box(&packet).encode(&mut out);
            black_box(out.as_slice());
        });
    });
    group.bench_function("packet_decode", |b| {
        b.iter(|| Header::decode(black_box(&packet_buf)).expect("valid packet header"));
    });

    group.finish();
}

fn bench_frame(c: &mut Criterion) {
    let mut group = c.benchmark_group("proto_frame");
    let bitstream = [0x5au8; 64];
    let payload = FramePayload {
        block_count: 2,
        metadata: FrameMetadata {
            display_time: 123_456_789_000,
            view_pose: Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.032, 1.65, -0.1],
            },
            fov: Fov {
                angle_left: -0.9,
                angle_right: 0.85,
                angle_up: 0.88,
                angle_down: -0.92,
            },
            flags: FrameFlags::KEYFRAME | FrameFlags::ALPHA_BLEND,
            reference: Some(41),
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
    let mut encoded = Vec::with_capacity(payload.encoded_len());
    payload.encode(&mut encoded).expect("encodes");

    let mut out = Vec::with_capacity(payload.encoded_len());
    group.bench_function("payload_encode", |b| {
        b.iter(|| {
            out.clear();
            black_box(&payload).encode(&mut out).expect("encodes");
            black_box(out.as_slice());
        });
    });
    group.bench_function("payload_decode", |b| {
        b.iter(|| FramePayload::decode(black_box(&encoded)).expect("decodes"));
    });

    group.finish();
}

fn bench_input(c: &mut Criterion) {
    let mut group = c.benchmark_group("proto_input");
    let pose = Pose {
        orientation: [0.0, 0.1, 0.0, 0.995],
        position: [0.0, 1.6, 0.0],
    };
    let velocity = Velocity {
        linear: [0.1, 0.0, -0.2],
        angular: [0.01, -0.02, 0.0],
    };
    let flags = PoseFlags::ORIENTATION_VALID
        | PoseFlags::POSITION_VALID
        | PoseFlags::ORIENTATION_TRACKED
        | PoseFlags::POSITION_TRACKED
        | PoseFlags::LINEAR_VELOCITY_VALID
        | PoseFlags::ANGULAR_VELOCITY_VALID;
    let records = [
        InputRecord::HeadPose(HeadPose {
            time: 100_000_000,
            flags,
            pose,
            velocity,
        }),
        InputRecord::ControllerPose(ControllerPose {
            time: 100_000_000,
            hand: Hand::Left,
            flags,
            grip: pose,
            aim: pose,
            velocity,
        }),
        InputRecord::ControllerPose(ControllerPose {
            time: 100_000_000,
            hand: Hand::Right,
            flags,
            grip: pose,
            aim: pose,
            velocity,
        }),
        InputRecord::ControllerInput(ControllerInput {
            time: 100_000_000,
            hand: Hand::Left,
            buttons: Buttons::PRIMARY_CLICK | Buttons::TRIGGER_TOUCH,
            trigger: 0.75,
            squeeze: 0.25,
            thumbstick: [0.5, -0.5],
        }),
        InputRecord::ControllerInput(ControllerInput {
            time: 100_000_000,
            hand: Hand::Right,
            buttons: Buttons::SECONDARY_TOUCH,
            trigger: 0.0,
            squeeze: 1.0,
            thumbstick: [0.0, 0.0],
        }),
        InputRecord::EyeGaze(EyeGaze {
            time: 100_000_000,
            flags: PoseFlags::ORIENTATION_VALID | PoseFlags::ORIENTATION_TRACKED,
            direction: [0.05, -0.02, -0.998],
        }),
    ];
    let mut encoded = Vec::with_capacity(512);
    for record in &records {
        record.encode(&mut encoded).expect("encodes");
    }

    let mut out = Vec::with_capacity(512);
    group.bench_function("batch_encode", |b| {
        b.iter(|| {
            out.clear();
            for record in black_box(&records) {
                record.encode(&mut out).expect("encodes");
            }
            black_box(out.as_slice());
        });
    });
    group.bench_function("batch_decode", |b| {
        b.iter(|| {
            let mut count = 0usize;
            for record in input::decode(black_box(&encoded)) {
                black_box(record.expect("decodes"));
                count += 1;
            }
            black_box(count)
        });
    });

    group.finish();
}

fn bench_feedback(c: &mut Criterion) {
    let mut group = c.benchmark_group("proto_feedback");
    let samples: Vec<ReceiveSample> = (0..32)
        .map(|i| ReceiveSample {
            counter: 10_000 + i,
            time_us: 1_000_000 + u32::try_from(i).expect("small") * 250,
        })
        .collect();
    let records = [
        FeedbackRecord::Loss(LossReport {
            highest_counter: 10_031,
            bitmap: vec![0xff; 32],
        }),
        FeedbackRecord::ReceiveTimes(samples),
        FeedbackRecord::FrameTimes(FrameTimes {
            stream: StreamId::VIDEO_LEFT,
            frame_index: 42,
            first_shard_received: NonZeroI64::new(1_000_000),
            reassembled: NonZeroI64::new(2_000_000),
            decode_start: NonZeroI64::new(2_100_000),
            decode_end: NonZeroI64::new(5_000_000),
            composited: NonZeroI64::new(7_000_000),
            displayed: NonZeroI64::new(11_000_000),
        }),
        FeedbackRecord::DisplayTiming(DisplayTiming {
            predicted_display_time: 11_111_111,
            predicted_display_period_ns: 11_111_111,
            latch_time: 9_000_000,
        }),
    ];
    let mut encoded = Vec::with_capacity(1024);
    for record in &records {
        record.encode(&mut encoded).expect("encodes");
    }

    let mut out = Vec::with_capacity(1024);
    group.bench_function("batch_encode", |b| {
        b.iter(|| {
            out.clear();
            for record in black_box(&records) {
                record.encode(&mut out).expect("encodes");
            }
            black_box(out.as_slice());
        });
    });
    group.bench_function("batch_decode", |b| {
        b.iter(|| {
            let mut count = 0usize;
            for record in feedback::decode(black_box(&encoded)) {
                black_box(record.expect("decodes"));
                count += 1;
            }
            black_box(count)
        });
    });

    group.finish();
}

fn bench_control_tlv(c: &mut Criterion) {
    let mut group = c.benchmark_group("proto_control");
    let hello = ControlMessage::Hello(Hello {
        version: ProtocolVersion::CURRENT,
        capabilities: Capabilities {
            codecs: CodecSet::H265 | CodecSet::AV1,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: TrackingSet::CONTROLLER_POSE
                | TrackingSet::CONTROLLER_INPUT
                | TrackingSet::HAPTICS
                | TrackingSet::EYE_GAZE,
            audio: AudioSet::OUTPUT | AudioSet::MICROPHONE,
        },
        device_name: Some("Quest 3".to_owned()),
        view_size: ViewSize {
            width: 2064,
            height: 2208,
        },
        refresh_rates_millihertz: vec![72_000, 90_000, 120_000],
        vendor_id: Some(0x2833),
        display_refresh_millihertz: Some(90_000),
        foveation: Some(Thousandths(700)),
        codec: Some(Codec::H265TenBit),
        blend: BlendSet::ALPHA_BLEND,
        eye_fovs: Some([Fov::default(), Fov::default()]),
        ipd_micrometers: Some(64_000),
    });
    let mut hello_buf = Vec::new();
    hello.encode_inner(&mut hello_buf).expect("encodes");

    let settings = ControlMessage::Settings(Settings {
        codec: Some(Codec::H265TenBit),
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
    });
    let mut settings_buf = Vec::new();
    settings.encode_inner(&mut settings_buf).expect("encodes");

    group.bench_function("hello_decode_inner", |b| {
        b.iter(|| ControlMessage::decode_inner(black_box(&hello_buf)).expect("decodes"));
    });
    group.bench_function("settings_decode_inner", |b| {
        b.iter(|| ControlMessage::decode_inner(black_box(&settings_buf)).expect("decodes"));
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_datagram,
    bench_frame,
    bench_input,
    bench_feedback,
    bench_control_tlv
);
criterion_main!(benches);
