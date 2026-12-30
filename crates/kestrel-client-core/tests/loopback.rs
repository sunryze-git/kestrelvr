//! The client core against a transport server on 127.0.0.1, with a decoder
//! that reads a made-up bitstream: `K` starts a keyframe, `P` a delta frame
//! and `X` a frame the decoder rejects.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_client_core::settings::{Setting, offered_by};
use kestrel_client_core::{
    Client, DecoderFactory, EyeView, FrameOutcome, FrameRecord, FrameSink, FrameTiming,
    PictureError, PoseSource, SinkError, State,
};
use kestrel_decode::{AccessUnit, DecodeError, DecodedFrame, Decoder, FrameStorage, Nv12Planes};
use kestrel_netsim::TcpProxy;
use kestrel_proto::control::{
    AlphaFormat, AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, Settings,
    Thousandths, TrackingSet,
};
use kestrel_proto::feedback::{FeedbackRecord, FrameTimes};
use kestrel_proto::frame::{FrameFlags, FrameMetadata};
use kestrel_proto::input::{
    Buttons, ControllerInput, ControllerPose, Haptics, HeadPose, InputRecord,
};
use kestrel_proto::{Fov, Hand, Pose, PoseFlags, Velocity, ViewSize};
use kestrel_transport::{
    ClientConfig, ClientKeys, Eye, Server, ServerConfig, ServerEvent, ServerKeys, ServerSession,
    XrClock,
};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(15);

struct FakeDecoder {
    awaiting_keyframe: bool,
}

impl Decoder for FakeDecoder {
    fn decode(
        &mut self,
        unit: &AccessUnit<'_>,
        output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let start = Instant::now();
        match unit.data.first() {
            Some(b'K') => self.awaiting_keyframe = false,
            _ if self.awaiting_keyframe => return Ok(()),
            Some(b'P') => {}
            // A decoder that conceals the error and keeps decoding.
            Some(b'S') => {
                return Err(DecodeError::NeedKeyframe {
                    frame_id: unit.frame_id,
                    reason: "test corruption, concealed".into(),
                });
            }
            _ => {
                self.awaiting_keyframe = true;
                return Err(DecodeError::NeedKeyframe {
                    frame_id: unit.frame_id,
                    reason: "test corruption".into(),
                });
            }
        }
        output.push(DecodedFrame {
            frame_id: unit.frame_id,
            timestamp_us: unit.timestamp_us,
            width: 2,
            height: 2,
            decode_start: start,
            decode_end: Instant::now(),
            storage: FrameStorage::Cpu(Nv12Planes {
                y: vec![0; 4],
                uv: vec![128; 2],
                y_stride: 2,
                uv_stride: 2,
            }),
        });
        Ok(())
    }

    fn flush(&mut self, _output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        self.awaiting_keyframe = true;
        Ok(())
    }
}

/// Paces at 500 Hz and remembers which frames it showed. With
/// `fails_pictures`, it cannot draw any picture. With `frozen_at`, it
/// predicts that display time for every frame.
#[derive(Default)]
struct RecordingSink {
    shown: Vec<(Eye, u32)>,
    alpha: [Option<AlphaFormat>; 2],
    refresh_millihertz: Option<u32>,
    eye_size: Option<ViewSize>,
    fails_pictures: bool,
    frozen_at: Option<i64>,
    wait_idle_calls: usize,
}

impl FrameSink for RecordingSink {
    fn set_refresh_rate(&mut self, millihertz: u32) {
        self.refresh_millihertz = Some(millihertz);
    }

    fn set_eye_size(&mut self, size: ViewSize) {
        self.eye_size = Some(size);
    }

    fn wait_idle(&mut self) {
        self.wait_idle_calls += 1;
    }

    fn wait_frame(&mut self) -> Result<FrameTiming, SinkError> {
        thread::sleep(Duration::from_millis(2));
        Ok(FrameTiming {
            predicted_display_time: self
                .frozen_at
                .unwrap_or_else(|| XrClock::monotonic().now() + 1_000_000),
            predicted_display_period_ns: 11_111_111,
        })
    }

    fn present(
        &mut self,
        _timing: &FrameTiming,
        eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError> {
        if self.fails_pictures && eyes.iter().any(Option::is_some) {
            return Err(Box::new(PictureError("test import failure".to_owned())));
        }
        self.alpha = eyes.map(|eye| eye.and_then(|view| view.alpha));
        for view in eyes.into_iter().flatten().filter(|view| view.is_new) {
            assert_eq!(view.frame.decoded.width, 2);
            self.shown.push((view.frame.eye, view.frame.frame_index));
        }
        Ok(XrClock::monotonic().now())
    }
}

/// A still head, a left controller pose, right controller buttons, and the
/// haptics received.
#[derive(Default)]
struct StillPoses {
    haptics: Vec<Haptics>,
}

impl PoseSource for StillPoses {
    fn sample(&mut self, time: i64, records: &mut Vec<InputRecord>) {
        let flags = PoseFlags::ORIENTATION_VALID | PoseFlags::POSITION_VALID;
        let pose = |height| Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.0, height, 0.0],
        };
        records.extend([
            InputRecord::HeadPose(HeadPose {
                time,
                flags,
                pose: pose(1.6),
                velocity: Velocity::default(),
            }),
            InputRecord::ControllerPose(ControllerPose {
                time,
                hand: Hand::Left,
                flags,
                grip: pose(1.2),
                aim: pose(1.2),
                velocity: Velocity::default(),
            }),
            InputRecord::ControllerInput(ControllerInput {
                time,
                hand: Hand::Right,
                buttons: Buttons::PRIMARY_CLICK | Buttons::PRIMARY_TOUCH,
                trigger: 1.0,
                squeeze: 0.0,
                thumbstick: [0.0; 2],
            }),
        ]);
    }

    fn haptics(&mut self, haptics: &Haptics) {
        self.haptics.push(*haptics);
    }
}

/// Decoders that read the made-up bitstream at either bit depth.
fn fake_decoders() -> DecoderFactory {
    Arc::new(|_| {
        Ok(Box::new(FakeDecoder {
            awaiting_keyframe: true,
        }) as Box<dyn Decoder>)
    })
}

fn loopback() -> SocketAddr {
    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)
}

fn capabilities(tracking: TrackingSet) -> Capabilities {
    Capabilities {
        codecs: CodecSet::H264 | CodecSet::H265 | CodecSet::H265_10BIT,
        fec: FecSet::REED_SOLOMON_GF16,
        tracking,
        audio: AudioSet::empty(),
    }
}

/// A server, a client core reaching it through a TCP relay, and the
/// accepted session.
struct Harness {
    server: Server,
    tcp: TcpProxy,
    session: ServerSession,
    events: Receiver<ServerEvent>,
    client: Client,
    sink: RecordingSink,
    poses: StillPoses,
    records: Vec<FrameRecord>,
    _keys: [TempDir; 2],
}

impl Harness {
    /// A server without controller support.
    fn new() -> Self {
        Self::with_server_tracking(TrackingSet::empty())
    }

    /// A server that supports `tracking`, and a client that supports
    /// controllers and haptics.
    fn with_server_tracking(tracking: TrackingSet) -> Self {
        Self::build(
            tracking,
            Codec::H265,
            RecordingSink::default(),
            fake_decoders(),
        )
    }

    /// A 10-bit stream to a client that opens its decoders with `decoders`
    /// and draws into `sink`.
    fn ten_bit(sink: RecordingSink, decoders: DecoderFactory) -> Self {
        Self::build(TrackingSet::empty(), Codec::H265TenBit, sink, decoders)
    }

    fn build(
        tracking: TrackingSet,
        codec: Codec,
        sink: RecordingSink,
        decoders: DecoderFactory,
    ) -> Self {
        let dirs = [
            tempfile::tempdir().expect("temporary directory"),
            tempfile::tempdir().expect("temporary directory"),
        ];
        let server_keys = ServerKeys::open(dirs[0].path()).expect("server keys");
        let client_keys = ClientKeys::open(dirs[1].path()).expect("client keys");
        server_keys
            .add_headset(client_keys.public_key(), None)
            .expect("headset stored");
        let server = Server::bind(ServerConfig::new(
            loopback(),
            capabilities(tracking),
            server_keys.clone(),
        ))
        .expect("binds");
        let tcp = TcpProxy::new(server.local_addr()).expect("relay binds");
        client_keys
            .add_server(&tcp.addr().to_string(), None, server_keys.public_key())
            .expect("server stored");
        let mut config = ClientConfig::new(
            tcp.addr(),
            capabilities(TrackingSet::all()),
            ViewSize {
                width: 64,
                height: 64,
            },
            vec![90_000],
            client_keys,
        );
        config.udp_bind = loopback();
        let client = Client::connect(config, decoders).expect("client starts");
        let (session, events) = server
            .accept()
            .expect("client arrives")
            .accept(Settings {
                codec: Some(codec),
                view_size: Some(ViewSize {
                    width: 64,
                    height: 64,
                }),
                refresh_millihertz: Some(90_000),
                bitrate_bps: Some(10_000_000),
                bitrate_mode: Some(BitrateMode::Fixed),
                microphone: None,
                ..Default::default()
            })
            .expect("session starts");
        let mut harness = Self {
            server,
            tcp,
            session,
            events,
            client,
            sink,
            poses: StillPoses::default(),
            records: Vec::new(),
            _keys: dirs,
        };
        harness.run_until("the session", |harness| {
            matches!(harness.client.state(), State::Streaming(_))
                || harness.client.ten_bit_failure().is_some()
        });
        harness
    }

    fn send(&self, eye: Eye, kind: u8) -> u32 {
        self.send_for(eye, kind, XrClock::monotonic().now())
    }

    /// Sends a frame stamped with `display_time`.
    fn send_for(&self, eye: Eye, kind: u8, display_time: i64) -> u32 {
        self.send_with(eye, kind, display_time, None)
    }

    /// Sends a delta frame that names the frame it references, as a 1.2
    /// server does.
    fn send_referencing(&self, eye: Eye, reference: u32) -> u32 {
        self.send_with(eye, b'P', XrClock::monotonic().now(), Some(reference))
    }

    fn send_with(&self, eye: Eye, kind: u8, display_time: i64, reference: Option<u32>) -> u32 {
        let metadata = FrameMetadata {
            display_time,
            view_pose: Pose::default(),
            fov: Fov::default(),
            flags: if kind == b'K' {
                FrameFlags::KEYFRAME
            } else {
                FrameFlags::empty()
            },
            reference,
            foveation: None,
        };
        self.session
            .send_frame(eye, &metadata, &[kind; 3000])
            .expect("frame sent")
    }

    /// Runs the render loop until `done` holds.
    fn run_until(&mut self, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.client
                .run_frame(&mut self.sink, &mut self.poses)
                .expect("the render loop runs");
            self.records.extend(self.client.take_records());
        }
    }

    fn outcome(&self, eye: Eye, frame_index: u32) -> Option<FrameOutcome> {
        self.records
            .iter()
            .find(|record| record.eye == eye && record.frame_index == frame_index)
            .map(|record| record.outcome)
    }

    /// Waits until the client answers clock queries on the current
    /// connection, so frames sent from now on reach its reassembler.
    fn wait_for_datagrams(&self) {
        let deadline = Instant::now() + TIMEOUT;
        while self.session.clock_offset().is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for datagrams");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits until a decoder reports having decoded `frame_index` of `eye`.
    fn wait_for_decode(&self, eye: Eye, frame_index: u32) {
        self.wait_for_server("the frame decoded", |event| match event {
            ServerEvent::Feedback(FeedbackRecord::FrameTimes(times))
                if times.stream == eye.stream()
                    && times.frame_index == frame_index
                    && times.decode_end.is_some() =>
            {
                Some(())
            }
            _ => None,
        });
    }

    /// Streams delta frames of `eye`, answering keyframe requests with a
    /// keyframe as a server does, until one of them is presented. Returns
    /// its index.
    fn stream_until_presented(&mut self, eye: Eye) -> u32 {
        let deadline = Instant::now() + TIMEOUT;
        let mut kind = b'P';
        loop {
            assert!(Instant::now() < deadline, "no {eye:?} frame was presented");
            let index = self.send(eye, kind);
            let wait_until = Instant::now() + Duration::from_millis(100);
            self.run_until("the frame", |harness| {
                harness.outcome(eye, index) == Some(FrameOutcome::Presented)
                    || Instant::now() > wait_until
            });
            if self.outcome(eye, index) == Some(FrameOutcome::Presented) {
                return index;
            }
            let requested = self.events.try_iter().any(|event| {
                matches!(event, ServerEvent::RecoveryRequested { eye: requested, .. } if requested == eye)
            });
            kind = if requested { b'K' } else { b'P' };
        }
    }

    fn wait_for_server<T>(&self, what: &str, mut pick: impl FnMut(ServerEvent) -> Option<T>) -> T {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let event = self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
            if let Some(picked) = pick(event) {
                return picked;
            }
        }
    }
}

#[test]
fn presents_frames_and_reports_their_stages() {
    let mut harness = Harness::new();
    assert_eq!(harness.sink.refresh_millihertz, Some(90_000));
    assert_eq!(
        harness.sink.eye_size,
        Some(ViewSize {
            width: 64,
            height: 64,
        })
    );
    for index in 0..10 {
        for eye in Eye::BOTH {
            let kind = if index == 0 { b'K' } else { b'P' };
            harness.send(eye, kind);
        }
        // One frame per present, so none is superseded.
        harness.run_until("the frame", |harness| {
            Eye::BOTH
                .iter()
                .all(|&eye| harness.outcome(eye, index).is_some())
        });
    }
    for eye in Eye::BOTH {
        for index in 0..10 {
            assert_eq!(harness.outcome(eye, index), Some(FrameOutcome::Presented));
        }
    }
    let record = harness.records.first().expect("a record");
    assert!(record.keyframe);
    assert!(record.decode_time().is_some());
    assert!(record.latency().is_some());

    let complete = |times: &FrameTimes| {
        times.first_shard_received.is_some()
            && times.reassembled.is_some()
            && times.decode_start.is_some()
            && times.decode_end.is_some()
            && times.composited.is_some()
            && times.displayed.is_some()
    };
    harness.wait_for_server("full frame times", |event| match event {
        ServerEvent::Feedback(FeedbackRecord::FrameTimes(times)) => complete(&times).then_some(()),
        _ => None,
    });
    harness.wait_for_server("a head pose", |event| {
        matches!(event, ServerEvent::Input(InputRecord::HeadPose(_))).then_some(())
    });
    let timing = harness.wait_for_server("display timing", |event| match event {
        ServerEvent::Feedback(FeedbackRecord::DisplayTiming(timing)) => Some(timing),
        _ => None,
    });
    assert_eq!(timing.predicted_display_period_ns, 11_111_111);
    // The sink predicts display 1 ms after it returns.
    assert!(timing.latch_time < timing.predicted_display_time);
}

#[test]
fn decoder_error_asks_for_a_keyframe_and_recovers() {
    let mut harness = Harness::new();
    let first = harness.send(Eye::Left, b'K');
    harness.send(Eye::Left, b'P');
    let corrupt = harness.send(Eye::Left, b'X');
    let skipped = harness.send(Eye::Left, b'P');
    let requested = harness.wait_for_server("a keyframe request", |event| match event {
        ServerEvent::RecoveryRequested {
            eye, frame_index, ..
        } => Some((eye, frame_index)),
        _ => None,
    });
    assert_eq!(requested, (Eye::Left, Some(corrupt)));

    let keyframe = harness.send(Eye::Left, b'K');
    // Workers report frames they drop on their own, so records can arrive
    // out of frame order.
    harness.run_until("the keyframe", |harness| {
        harness.outcome(Eye::Left, keyframe).is_some()
            && harness.outcome(Eye::Left, skipped).is_some()
    });
    assert_eq!(
        harness
            .outcome(Eye::Left, first)
            .map(FrameOutcome::is_decoded),
        Some(true)
    );
    assert_eq!(
        harness.outcome(Eye::Left, corrupt),
        Some(FrameOutcome::Undecodable)
    );
    // The worker holds it back, or the transport drops it if it arrives
    // after the decoder failed.
    assert!(matches!(
        harness.outcome(Eye::Left, skipped),
        Some(FrameOutcome::Skipped | FrameOutcome::Lost)
    ));
    assert_eq!(
        harness.outcome(Eye::Left, keyframe),
        Some(FrameOutcome::Presented)
    );
    assert!(harness.sink.shown.contains(&(Eye::Left, keyframe)));
}

#[test]
fn frames_after_an_undecoded_one_are_not_decoded_until_a_keyframe() {
    fn send_and_show(harness: &mut Harness, kind: u8) -> Option<FrameOutcome> {
        let index = harness.send(Eye::Left, kind);
        harness.run_until("the frame", |harness| {
            harness.outcome(Eye::Left, index).is_some()
        });
        harness.outcome(Eye::Left, index)
    }
    let mut harness = Harness::new();
    assert_eq!(
        send_and_show(&mut harness, b'K'),
        Some(FrameOutcome::Presented)
    );
    assert_eq!(
        send_and_show(&mut harness, b'S'),
        Some(FrameOutcome::Undecodable)
    );
    // The decoder failed, so the transport drops frames until a keyframe.
    let dropped = harness.send(Eye::Left, b'P');
    assert_eq!(
        send_and_show(&mut harness, b'K'),
        Some(FrameOutcome::Presented)
    );
    assert_eq!(
        send_and_show(&mut harness, b'P'),
        Some(FrameOutcome::Presented)
    );
    let dropped = harness.outcome(Eye::Left, dropped);
    assert!(
        matches!(dropped, Some(FrameOutcome::Lost | FrameOutcome::Skipped)),
        "{dropped:?}"
    );
    let [left, right] = harness.client.display_stats();
    assert!(left.refreshes > left.frozen, "{left:?}");
    // The right eye has shown nothing since the left showed its first frame.
    assert!(right.refreshes > 0);
    assert_eq!(right.frozen, right.refreshes);
}

#[test]
fn a_frame_referencing_an_older_one_recovers_the_stream() {
    let mut harness = Harness::new();
    let first = harness.send(Eye::Left, b'K');
    harness.run_until("the keyframe", |harness| {
        harness.outcome(Eye::Left, first).is_some()
    });
    // A frame that references one the client never received.
    let unreferenced = harness.send_referencing(Eye::Left, 1000);
    let (frame_index, reference) =
        harness.wait_for_server("a recovery request", |event| match event {
            ServerEvent::RecoveryRequested {
                eye: Eye::Left,
                frame_index,
                reference,
            } => Some((frame_index, reference)),
            _ => None,
        });
    assert_eq!((frame_index, reference), (Some(unreferenced), Some(first)));
    let recovery = harness.send_referencing(Eye::Left, first);
    harness.run_until("the recovery frame", |harness| {
        harness.outcome(Eye::Left, recovery).is_some()
            && harness.outcome(Eye::Left, unreferenced).is_some()
    });
    assert_eq!(
        harness.outcome(Eye::Left, unreferenced),
        Some(FrameOutcome::Lost)
    );
    assert_eq!(
        harness.outcome(Eye::Left, recovery),
        Some(FrameOutcome::Presented)
    );
    let record = harness
        .records
        .iter()
        .find(|record| record.frame_index == recovery && record.eye == Eye::Left)
        .expect("a record");
    assert_eq!(record.reference, Some(first));
}

#[test]
fn frames_wait_for_their_display_time() {
    let mut harness = Harness::new();
    let first_time = XrClock::monotonic().now();
    let first_left = harness.send_for(Eye::Left, b'K', first_time);
    let first_right = harness.send_for(Eye::Right, b'K', first_time);
    harness.run_until("the keyframes", |harness| {
        harness.outcome(Eye::Left, first_left).is_some()
            && harness.outcome(Eye::Right, first_right).is_some()
    });

    let display_time = XrClock::monotonic().now() + 60_000_000;
    let held_left = harness.send_for(Eye::Left, b'P', display_time);
    let held_right = harness.send_for(Eye::Right, b'P', display_time);
    harness.run_until("the held frames", |harness| {
        harness.outcome(Eye::Left, held_left).is_some()
            && harness.outcome(Eye::Right, held_right).is_some()
    });
    for (eye, index) in [(Eye::Left, held_left), (Eye::Right, held_right)] {
        let record = harness
            .records
            .iter()
            .find(|record| record.eye == eye && record.frame_index == index)
            .expect("a record");
        assert_eq!(record.outcome, FrameOutcome::Presented);
        let displayed = record.times.displayed.expect("a display time").get();
        // The sink's display times are about 2 ms apart, and the client treats
        // its period as 11.1 ms.
        assert!(displayed >= display_time - 5_600_000);
        assert!(displayed < display_time);
    }

    // A display time that cannot be right does not hold the frame back.
    let far = XrClock::monotonic().now() + 10_000_000_000;
    let at_once = harness.send_for(Eye::Left, b'P', far);
    harness.run_until("the far frame", |harness| {
        harness.outcome(Eye::Left, at_once).is_some()
    });
    let record = harness.records.last().expect("a record");
    assert_eq!(record.outcome, FrameOutcome::Presented);
    assert!(record.times.displayed.expect("a display time").get() < far - 9_000_000_000);
}

#[test]
fn dropping_the_client_ends_its_audio_stream() {
    let mut harness = Harness::new();
    let audio = harness.client.take_audio().expect("the audio stream");
    drop(harness.client);
    assert!(matches!(
        audio.packets.recv_timeout(TIMEOUT),
        Err(RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn repeated_pictures_keep_their_alpha_band_while_reconnecting() {
    let mut harness = Harness::new();
    let set_layout = |harness: &mut Harness, scale| {
        let alpha = Some(AlphaFormat {
            scale,
            picture_height: 64,
        });
        harness
            .session
            .send_settings(Settings {
                alpha,
                ..Settings::default()
            })
            .expect("sent the alpha layout");
        harness.run_until("the alpha layout", |harness| {
            matches!(harness.client.state(), State::Streaming(info) if info.settings.alpha == alpha)
        });
        alpha
    };
    let alpha = set_layout(&mut harness, 2);
    let display = XrClock::monotonic().now();
    for eye in Eye::BOTH {
        harness.send_for(eye, b'K', display);
    }
    harness.run_until("the first pair", |harness| harness.sink.shown.len() == 2);
    assert_eq!(harness.sink.alpha, [alpha; 2]);

    // Settings for the next pictures can arrive before the pictures do.
    let next = set_layout(&mut harness, 4);
    assert_eq!(harness.sink.alpha, [alpha; 2]);
    let display = XrClock::monotonic().now();
    for eye in Eye::BOTH {
        harness.send_for(eye, b'K', display);
    }
    harness.run_until("the next pair", |harness| harness.sink.shown.len() == 4);
    assert_eq!(harness.sink.alpha, [next; 2]);

    harness.tcp.set_stalled(true);
    harness.tcp.cut();
    harness.run_until("a lost link", |harness| {
        matches!(harness.client.state(), State::Reconnecting)
    });
    assert_eq!(harness.sink.alpha, [next; 2]);
}

#[test]
fn resumes_after_the_link_drops() {
    let mut harness = Harness::new();
    let before = harness.send(Eye::Right, b'K');
    harness.run_until("the first frame", |harness| {
        harness.outcome(Eye::Right, before).is_some()
    });

    harness.tcp.cut();
    harness.wait_for_server("the resume", |event| {
        matches!(event, ServerEvent::Resumed).then_some(())
    });
    // Frames sent before the client has taken the new connection are lost,
    // so keep sending keyframes, as a server does after a resume.
    let deadline = Instant::now() + TIMEOUT;
    let presented = loop {
        assert!(Instant::now() < deadline, "no frame after the resume");
        let index = harness.send(Eye::Right, b'K');
        let wait_until = Instant::now() + Duration::from_millis(100);
        harness.run_until("the keyframe", |harness| {
            harness.outcome(Eye::Right, index).is_some() || Instant::now() > wait_until
        });
        if harness.outcome(Eye::Right, index) == Some(FrameOutcome::Presented) {
            break index;
        }
    };
    assert!(presented > before);
    harness.run_until("the resumed state", |harness| {
        matches!(harness.client.state(), State::Streaming(_))
    });
}

#[test]
fn decodes_after_a_resume_whose_keyframe_beat_the_resume_event() {
    let mut harness = Harness::new();
    let before = harness.send(Eye::Right, b'K');
    harness.run_until("the first frame", |harness| {
        harness.outcome(Eye::Right, before).is_some()
    });

    // The render loop stays paused until the decoders have taken the resumed
    // stream's keyframe, as after the client process was stopped and
    // continued: the transport and decoder threads run first.
    harness.tcp.cut();
    harness.wait_for_server("the resume", |event| {
        matches!(event, ServerEvent::Resumed).then_some(())
    });
    harness.wait_for_datagrams();
    harness.send(Eye::Right, b'K');
    let delta = harness.send(Eye::Right, b'P');
    // Overflow the 4-frame slot so `delta` is superseded and reported while
    // the render loop is still paused.
    let mut last = delta;
    for _ in 0..4 {
        last = harness.send(Eye::Right, b'P');
    }
    harness.wait_for_decode(Eye::Right, delta);

    // The decoders that took the keyframe keep decoding, so the next delta
    // frame is shown without another keyframe.
    assert_eq!(harness.stream_until_presented(Eye::Right), last + 1);
}

#[test]
fn restarted_decoders_ask_for_a_keyframe() {
    let mut harness = Harness::new();
    let first = harness.send(Eye::Left, b'K');
    harness.run_until("the first frame", |harness| {
        harness.outcome(Eye::Left, first).is_some()
    });

    // A codec change restarts the decoders after the frames that follow it
    // may already have reached the old ones.
    harness
        .session
        .send_settings(Settings {
            codec: Some(Codec::H264),
            ..Settings::default()
        })
        .expect("settings sent");
    let delta = harness.send(Eye::Left, b'P');
    let mut last = delta;
    for _ in 0..4 {
        last = harness.send(Eye::Left, b'P');
    }
    harness.wait_for_decode(Eye::Left, delta);
    harness.run_until("the new decoders", |harness| {
        matches!(
            harness.client.state(),
            State::Streaming(info) if info.settings.codec == Some(Codec::H264)
        )
    });

    assert!(harness.stream_until_presented(Eye::Left) > last);
}

#[test]
fn controllers_reach_the_server_and_haptics_come_back() {
    let mut harness = Harness::with_server_tracking(TrackingSet::all());
    let pose = harness.wait_for_server("a controller pose", |event| match event {
        ServerEvent::Input(InputRecord::ControllerPose(pose)) => Some(pose),
        _ => None,
    });
    assert_eq!(pose.hand, Hand::Left);
    let input = harness.wait_for_server("controller buttons", |event| match event {
        ServerEvent::Input(InputRecord::ControllerInput(input)) => Some(input),
        _ => None,
    });
    assert_eq!(
        (input.hand, input.buttons, input.trigger),
        (
            Hand::Right,
            Buttons::PRIMARY_CLICK | Buttons::PRIMARY_TOUCH,
            1.0
        )
    );

    harness.wait_for_datagrams();
    let vibration = Haptics {
        hand: Hand::Right,
        duration_ns: -1,
        frequency_hz: 0.0,
        amplitude: 0.5,
    };
    harness
        .session
        .send_haptics(&[vibration])
        .expect("haptics sent");
    harness.run_until("the haptics", |harness| !harness.poses.haptics.is_empty());
    assert_eq!(harness.poses.haptics, [vibration]);
}

#[test]
fn controller_records_need_the_tracking_bits() {
    let mut harness = Harness::with_server_tracking(TrackingSet::CONTROLLER_INPUT);
    let mut head_poses = 0;
    let mut controller_inputs = 0;
    harness.run_until("20 frames", |_| {
        head_poses += 1;
        head_poses > 20
    });
    harness.wait_for_server("controller buttons", |event| match event {
        ServerEvent::Input(InputRecord::ControllerPose(_)) => {
            panic!("a controller pose was sent without its tracking bit")
        }
        ServerEvent::Input(InputRecord::ControllerInput(_)) => {
            controller_inputs += 1;
            (controller_inputs == 10).then_some(())
        }
        _ => None,
    });
}

#[test]
fn the_server_answers_a_settings_request_during_the_stream() {
    let mut harness = Harness::new();
    let State::Streaming(info) = harness.client.state() else {
        unreachable!("the harness starts streaming");
    };
    assert_eq!(
        offered_by(info.server_version),
        Setting::ALL,
        "a server of this version takes every setting"
    );
    let request = Settings {
        bitrate_bps: Some(8_000_000),
        pacing: Some(Thousandths(0)),
        max_parity: Some(Thousandths(200)),
        ..Settings::default()
    };
    harness.client.request_settings(request).expect("sent");
    let received = harness.wait_for_server("the request", |event| match event {
        ServerEvent::SettingsRequested(received) => Some(received),
        _ => None,
    });
    assert_eq!(received, request);
    let applied = harness
        .session
        .answer_settings_request(received)
        .expect("answered");
    harness.run_until("the answer", |harness| {
        matches!(
            harness.client.state(),
            State::Streaming(info) if info.settings == applied
        )
    });
    assert_eq!(applied.bitrate_bps, Some(8_000_000));
    assert_eq!(applied.pacing, Some(Thousandths(0)));
}

/// Runs `harness` until its client gives up 10-bit video, then checks that
/// it comes back offering and asking for 8-bit H.265, and returns why.
fn reconnects_for_eight_bit(harness: &mut Harness) -> String {
    harness.run_until("the 10-bit failure", |harness| {
        harness.client.ten_bit_failure().is_some()
    });
    assert!(matches!(harness.client.state(), State::Reconnecting));
    let incoming = harness.server.accept().expect("the client comes back");
    assert!(
        !incoming
            .hello()
            .capabilities
            .codecs
            .contains(CodecSet::H265_10BIT)
    );
    assert_eq!(incoming.hello().codec, Some(Codec::H265));
    harness
        .client
        .ten_bit_failure()
        .expect("the failure is kept")
        .to_owned()
}

#[test]
fn a_ten_bit_decoder_that_fails_brings_the_client_back_in_eight_bit() {
    let decoders: DecoderFactory = Arc::new(|codec| match codec {
        kestrel_decode::Codec::H265Main10 => {
            Err(DecodeError::Backend("no Main 10 here".to_owned()))
        }
        _ => Ok(Box::new(FakeDecoder {
            awaiting_keyframe: true,
        }) as Box<dyn Decoder>),
    });
    let mut harness = Harness::ten_bit(RecordingSink::default(), decoders);
    let reason = reconnects_for_eight_bit(&mut harness);
    assert!(reason.contains("no Main 10 here"), "{reason}");
}

/// A decoder that takes every access unit and returns no picture.
struct SilentDecoder {
    polls: Arc<AtomicUsize>,
}

impl Decoder for SilentDecoder {
    fn decode(
        &mut self,
        _unit: &AccessUnit<'_>,
        _output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        Ok(())
    }

    fn poll(&mut self, _output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        self.polls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn flush(&mut self, _output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        Ok(())
    }
}

fn silent_ten_bit() -> (Harness, Arc<AtomicUsize>) {
    let polls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&polls);
    let decoders: DecoderFactory = Arc::new(move |_| {
        Ok(Box::new(SilentDecoder {
            polls: Arc::clone(&counter),
        }))
    });
    let harness = Harness::ten_bit(RecordingSink::default(), decoders);
    harness.wait_for_datagrams();
    (harness, polls)
}

#[test]
fn a_ten_bit_decoder_without_pictures_brings_the_client_back_in_eight_bit() {
    let (mut harness, _) = silent_ten_bit();
    let deadline = Instant::now() + TIMEOUT;
    while harness.client.ten_bit_failure().is_none() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the 10-bit failure"
        );
        harness.send(Eye::Left, b'K');
        harness.send(Eye::Right, b'K');
        harness
            .client
            .run_frame(&mut harness.sink, &mut harness.poses)
            .expect("the render loop runs");
        thread::sleep(Duration::from_millis(10));
    }
    let reason = reconnects_for_eight_bit(&mut harness);
    assert!(reason.contains("no picture came out"), "{reason}");
}

#[test]
fn a_pause_in_a_ten_bit_stream_does_not_count_against_its_decoder() {
    let (mut harness, polls) = silent_ten_bit();
    harness.send(Eye::Left, b'K');
    harness.send(Eye::Right, b'K');
    let quiet_until = Instant::now() + Duration::from_secs(4);
    while Instant::now() < quiet_until {
        harness
            .client
            .run_frame(&mut harness.sink, &mut harness.poses)
            .expect("the render loop runs");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(harness.client.ten_bit_failure(), None);
    let calls = polls.load(Ordering::Relaxed);
    eprintln!("{calls} decoder polls across both eyes in a four-second pause");
    assert!((2..=2_000).contains(&calls), "decoder polls: {calls}");
}

#[test]
fn a_ten_bit_picture_the_sink_cannot_draw_brings_the_client_back_in_eight_bit() {
    let sink = RecordingSink {
        fails_pictures: true,
        ..RecordingSink::default()
    };
    let mut harness = Harness::ten_bit(sink, fake_decoders());
    harness.wait_for_datagrams();
    harness.send(Eye::Left, b'K');
    harness.send(Eye::Right, b'K');
    let reason = reconnects_for_eight_bit(&mut harness);
    assert!(reason.contains("test import failure"), "{reason}");
}

#[test]
fn an_eight_bit_picture_the_sink_cannot_draw_ends_the_render_loop() {
    let mut harness = Harness::new();
    harness.sink.fails_pictures = true;
    harness.wait_for_datagrams();
    harness.send(Eye::Left, b'K');
    harness.send(Eye::Right, b'K');
    let deadline = Instant::now() + TIMEOUT;
    let error = loop {
        assert!(Instant::now() < deadline, "timed out waiting for the error");
        if let Err(error) = harness
            .client
            .run_frame(&mut harness.sink, &mut harness.poses)
        {
            break error;
        }
    };
    assert!(error.to_string().contains("test import failure"), "{error}");
    assert!(harness.client.ten_bit_failure().is_none());
}

/// A decoder that finishes each frame shortly after `decode` returns, so the
/// picture only becomes ready when `poll` is called.
struct DelayedDecoder {
    ready: Vec<(Instant, DecodedFrame)>,
}

impl Decoder for DelayedDecoder {
    fn decode(
        &mut self,
        unit: &AccessUnit<'_>,
        _output: &mut Vec<DecodedFrame>,
    ) -> Result<(), DecodeError> {
        let now = Instant::now();
        self.ready.push((
            now + Duration::from_millis(5),
            DecodedFrame {
                frame_id: unit.frame_id,
                timestamp_us: unit.timestamp_us,
                width: 2,
                height: 2,
                decode_start: now,
                decode_end: now,
                storage: FrameStorage::Cpu(Nv12Planes {
                    y: vec![0; 4],
                    uv: vec![128; 2],
                    y_stride: 2,
                    uv_stride: 2,
                }),
            },
        ));
        Ok(())
    }

    fn flush(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        output.extend(self.ready.drain(..).map(|(_, frame)| frame));
        Ok(())
    }

    fn poll(&mut self, output: &mut Vec<DecodedFrame>) -> Result<(), DecodeError> {
        let now = Instant::now();
        let mut remaining = Vec::new();
        for (ready_at, mut frame) in self.ready.drain(..) {
            if now >= ready_at {
                frame.decode_end = now;
                output.push(frame);
            } else {
                remaining.push((ready_at, frame));
            }
        }
        self.ready = remaining;
        Ok(())
    }
}

#[test]
fn delayed_decoder_output_drains_without_another_network_frame() {
    let decoders: DecoderFactory =
        Arc::new(|_| Ok(Box::new(DelayedDecoder { ready: Vec::new() }) as Box<dyn Decoder>));
    let mut harness = Harness::build(
        TrackingSet::empty(),
        Codec::H265,
        RecordingSink::default(),
        decoders,
    );
    harness.wait_for_datagrams();
    let display_time = XrClock::monotonic().now();
    let left = harness.send_for(Eye::Left, b'K', display_time);
    let right = harness.send_for(Eye::Right, b'K', display_time);
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        harness
            .client
            .run_frame(&mut harness.sink, &mut harness.poses)
            .expect("the render loop runs");
        harness.records.extend(harness.client.take_records());
        if harness.outcome(Eye::Left, left).is_some()
            && harness.outcome(Eye::Right, right).is_some()
        {
            break;
        }
    }
    assert_eq!(
        harness.outcome(Eye::Left, left),
        Some(FrameOutcome::Presented),
        "left eye frame stayed stuck in the decoder without a second network frame"
    );
    assert_eq!(
        harness.outcome(Eye::Right, right),
        Some(FrameOutcome::Presented),
        "right eye frame stayed stuck in the decoder without a second network frame"
    );
}

#[test]
fn eyes_wait_for_matching_display_time_before_presenting() {
    let mut harness = Harness::new();
    harness.wait_for_datagrams();
    let display_time = XrClock::monotonic().now();
    // The client shows an eye alone after 30 ms, which a busy machine can take
    // for a few refreshes.
    harness.sink.frozen_at = Some(display_time);
    let left = harness.send_for(Eye::Left, b'K', display_time);
    for _ in 0..50 {
        harness
            .client
            .run_frame(&mut harness.sink, &mut harness.poses)
            .expect("the render loop runs");
        harness.records.extend(harness.client.take_records());
    }
    assert_eq!(
        harness.outcome(Eye::Left, left),
        None,
        "left eye presented before its right eye partner arrived"
    );

    let right = harness.send_for(Eye::Right, b'K', display_time);
    harness.run_until("both eyes paired", |harness| {
        harness.outcome(Eye::Left, left).is_some() && harness.outcome(Eye::Right, right).is_some()
    });
    let left_record = harness
        .records
        .iter()
        .find(|record| record.eye == Eye::Left && record.frame_index == left)
        .expect("left record");
    let right_record = harness
        .records
        .iter()
        .find(|record| record.eye == Eye::Right && record.frame_index == right)
        .expect("right record");
    assert_eq!(left_record.outcome, FrameOutcome::Presented);
    assert_eq!(right_record.outcome, FrameOutcome::Presented);
    assert_eq!(left_record.times.displayed, right_record.times.displayed);
}

#[test]
fn wait_idle_runs_before_dropping_shown_frames() {
    let mut harness = Harness::new();
    let display_time = XrClock::monotonic().now();
    let left = harness.send_for(Eye::Left, b'K', display_time);
    let right = harness.send_for(Eye::Right, b'K', display_time);
    harness.run_until("initial frames", |harness| {
        harness.outcome(Eye::Left, left).is_some() && harness.outcome(Eye::Right, right).is_some()
    });
    assert_eq!(harness.sink.wait_idle_calls, 0);

    // A codec change clears shown frames and must wait for the sink first.
    harness
        .session
        .send_settings(Settings {
            codec: Some(Codec::H264),
            ..Settings::default()
        })
        .expect("settings sent");
    harness.run_until("codec change", |harness| {
        matches!(
            harness.client.state(),
            State::Streaming(info) if info.settings.codec == Some(Codec::H264)
        )
    });
    assert_eq!(
        harness.sink.wait_idle_calls, 1,
        "codec change did not call sink.wait_idle()"
    );

    // The end of the session closes the client, which must wait for the sink.
    harness.session.close();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        assert!(Instant::now() < deadline, "timed out waiting for close");
        if harness
            .client
            .run_frame(&mut harness.sink, &mut harness.poses)
            .is_err()
        {
            break;
        }
    }
    assert_eq!(
        harness.sink.wait_idle_calls, 2,
        "session close did not call sink.wait_idle()"
    );

    // A 10-bit fallback clears shown frames and must wait for the sink first.
    let sink = RecordingSink {
        fails_pictures: true,
        ..RecordingSink::default()
    };
    let mut ten_bit = Harness::ten_bit(sink, fake_decoders());
    ten_bit.wait_for_datagrams();
    let t = XrClock::monotonic().now();
    ten_bit.send_for(Eye::Left, b'K', t);
    ten_bit.send_for(Eye::Right, b'K', t);
    reconnects_for_eight_bit(&mut ten_bit);
    assert!(
        ten_bit.sink.wait_idle_calls >= 1,
        "10-bit fallback did not call sink.wait_idle()"
    );
}
