use std::hint::black_box;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use criterion::{Criterion, criterion_group, criterion_main};
use kestrel_client_core::bench_support::{SlotPairingHarness, pair_frames};
use kestrel_client_core::{
    Client, DecoderFactory, EyeView, FrameSink, FrameTiming, PoseSource, SinkError, State,
};
use kestrel_decode::{AccessUnit, DecodeError, DecodedFrame, Decoder, FrameStorage, Nv12Planes};
use kestrel_proto::control::{
    AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, Settings, TrackingSet,
};
use kestrel_proto::input::{HeadPose, InputRecord};
use kestrel_proto::{Pose, PoseFlags, Velocity, ViewSize};
use kestrel_transport::{ClientConfig, ClientKeys, Server, ServerConfig, ServerKeys, XrClock};

const PERIOD_NS: i64 = 8_333_333;

fn bench_pairing(c: &mut Criterion) {
    let mut group = c.benchmark_group("pairing");
    let t0 = 1_000_000_000i64;
    let t1 = t0 + PERIOD_NS;
    let t2 = t1 + PERIOD_NS;
    let t3 = t2 + PERIOD_NS;
    let timing = FrameTiming {
        predicted_display_time: t3,
        predicted_display_period_ns: PERIOD_NS,
    };

    group.bench_function("select_frames_1x1_pair", |b| {
        b.iter(|| {
            pair_frames(
                black_box([&[t3], &[t3]]),
                black_box([Some(t2), Some(t2)]),
                black_box(&timing),
            )
        });
    });

    group.bench_function("select_frames_4x4_pair", |b| {
        b.iter(|| {
            pair_frames(
                black_box([&[t0, t1, t2, t3], &[t0, t1, t2, t3]]),
                black_box([Some(t0 - PERIOD_NS), Some(t0 - PERIOD_NS)]),
                black_box(&timing),
            )
        });
    });

    group.bench_function("select_frames_delayed_partner", |b| {
        b.iter(|| {
            pair_frames(
                black_box([&[t3], &[]]),
                black_box([Some(t2), Some(t2)]),
                black_box(&timing),
            )
        });
    });

    let mut harness_1 = SlotPairingHarness::new();
    group.bench_function("choose_from_slots_1x1", |b| {
        b.iter(|| black_box(harness_1.step(1, black_box(&timing))));
    });

    let mut harness_3 = SlotPairingHarness::new();
    group.bench_function("choose_from_slots_3x3_supersede", |b| {
        b.iter(|| black_box(harness_3.step(3, black_box(&timing))));
    });

    group.finish();
}

struct NullDecoder;

impl Decoder for NullDecoder {
    fn decode(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let now = Instant::now();
        output.push(DecodedFrame {
            frame_id: unit.frame_id,
            timestamp_us: unit.timestamp_us,
            width: 2,
            height: 2,
            decode_start: now,
            decode_end: now,
            storage: FrameStorage::Cpu(Nv12Planes::default()),
        });
        Ok(())
    }

    fn flush(&mut self, _output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        Ok(())
    }
}

struct InstantSink {
    clock: XrClock,
    display_time: i64,
}

impl FrameSink for InstantSink {
    fn wait_frame(&mut self) -> Result<FrameTiming, SinkError> {
        self.display_time += PERIOD_NS;
        Ok(FrameTiming {
            predicted_display_time: self.display_time,
            predicted_display_period_ns: PERIOD_NS,
        })
    }

    fn present(
        &mut self,
        _timing: &FrameTiming,
        _eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError> {
        Ok(self.clock.now())
    }
}

struct FixedPoses;

impl PoseSource for FixedPoses {
    fn sample(&mut self, time: i64, records: &mut Vec<InputRecord>) {
        records.push(InputRecord::HeadPose(HeadPose {
            time,
            flags: PoseFlags::ORIENTATION_VALID | PoseFlags::POSITION_VALID,
            pose: Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.0, 1.6, 0.0],
            },
            velocity: Velocity::default(),
        }));
    }
}

fn bench_run_frame(c: &mut Criterion) {
    let dir_s = tempfile::tempdir().expect("server temp dir");
    let dir_c = tempfile::tempdir().expect("client temp dir");
    let server_keys = ServerKeys::open(dir_s.path()).expect("server keys");
    let client_keys = ClientKeys::open(dir_c.path()).expect("client keys");
    server_keys
        .add_headset(client_keys.public_key(), None)
        .expect("headset stored");
    let caps = Capabilities {
        codecs: CodecSet::H265,
        fec: FecSet::REED_SOLOMON_GF16,
        tracking: TrackingSet::empty(),
        audio: AudioSet::empty(),
    };
    let loopback = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0);
    let server =
        Server::bind(ServerConfig::new(loopback, caps, server_keys.clone())).expect("server binds");
    client_keys
        .add_server(
            &server.local_addr().to_string(),
            None,
            server_keys.public_key(),
        )
        .expect("server stored");
    let mut config = ClientConfig::new(
        server.local_addr(),
        caps,
        ViewSize {
            width: 64,
            height: 64,
        },
        vec![120_000],
        client_keys,
    );
    config.udp_bind = loopback;
    let decoders: DecoderFactory = Arc::new(|_| Ok(Box::new(NullDecoder)));
    let mut client = Client::connect(config, decoders).expect("client connects");
    let (_session, _events) = server
        .accept()
        .expect("server accepts")
        .accept(Settings {
            codec: Some(Codec::H265),
            view_size: Some(ViewSize {
                width: 64,
                height: 64,
            }),
            refresh_millihertz: Some(120_000),
            bitrate_bps: Some(10_000_000),
            bitrate_mode: Some(BitrateMode::Fixed),
            ..Default::default()
        })
        .expect("session starts");
    let clock = XrClock::monotonic();
    let mut sink = InstantSink {
        display_time: clock.now(),
        clock,
    };
    let mut poses = FixedPoses;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(client.state(), State::Streaming(_)) {
        assert!(Instant::now() < deadline, "timed out waiting for streaming");
        client
            .run_frame(&mut sink, &mut poses)
            .expect("handshake run_frame");
        std::thread::sleep(Duration::from_millis(1));
    }

    let mut group = c.benchmark_group("client_loop");
    group.bench_function("run_frame_steady", |b| {
        b.iter(|| {
            client
                .run_frame(&mut sink, &mut poses)
                .expect("steady run_frame");
            black_box(client.drain_records().count())
        });
    });
    group.finish();
}

criterion_group!(benches, bench_pairing, bench_run_frame);
criterion_main!(benches);
