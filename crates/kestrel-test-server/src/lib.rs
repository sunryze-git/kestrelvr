//! A stand-in for `kestrel-session` that streams moving test content, for
//! testing clients without Monado or an OpenXR app.
//!
//! [`TestServer`] accepts one headset at a time, encodes both eyes with
//! `kestrel-encode` on the GPU at the configured refresh rate and sends them
//! with `kestrel-transport`. The content scrolls on its own and follows the
//! head pose the client sends, so pose upload is visible. Keyframe requests
//! and resumes are answered with an IDR frame, and one frame can be corrupted
//! on purpose to test recovery. With [`Config::vibrate`] it also vibrates the
//! controllers in a fixed pattern.

mod scene;

use std::f32::consts::PI;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::{Duration, Instant};

use ash::vk;
use kestrel_encode::{BitDepth, Device, Encoder, FrameType, RateControl};
use kestrel_proto::control::{
    AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, Settings, TrackingSet,
};
use kestrel_proto::feedback;
use kestrel_proto::frame::{FrameFlags, FrameMetadata};
use kestrel_proto::input::{Haptics, InputRecord};
use kestrel_proto::{Fov, Hand, Pose, ViewSize};
use kestrel_transport::{
    CloseCause, Eye, Incoming, PairingRequest, Server, ServerConfig, ServerEvent, ServerKeys,
    ServerSession, monotonic_ns,
};

use crate::scene::{EyeScene, PERIOD};

/// Content scroll speed in pixels per second, horizontally and vertically.
const SCROLL: (f64, f64) = (90.0, 30.0);

/// How far the content moves per radian of head rotation, in pixels.
const PIXELS_PER_RADIAN: f32 = 600.0;

/// The corrupted frame is cut to its start code, NAL header and the first
/// bytes of the slice header. libavcodec rejects that; garbage slice data
/// of the right length is not reliably detected: it decoded without an
/// error flag in RADV streams.
const CORRUPTION_KEEPS: usize = 8;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error(transparent)]
    Transport(#[from] kestrel_transport::Error),
    #[error(transparent)]
    Encode(#[from] kestrel_encode::Error),
    #[error("{call} failed: {result}")]
    Vulkan {
        call: &'static str,
        result: vk::Result,
    },
    #[error("the GPU has no memory type with {0:?}")]
    NoMemoryType(vk::MemoryPropertyFlags),
}

/// Test server settings. [`Config::new`] fills in defaults.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
    pub listen: SocketAddr,
    /// UDP port to bind, or 0 for any free port.
    pub udp_port: u16,
    /// UDP port named to clients that reach the server through a relay.
    pub advertised_udp_port: Option<u16>,
    /// Per-eye picture size. Even.
    pub width: u32,
    pub height: u32,
    pub refresh_millihertz: u32,
    pub bitrate_bps: u64,
    /// Parity shards per data shard.
    pub parity_ratio: f32,
    /// Index of a left-eye frame that is sent cut short, so the client has
    /// to ask for a keyframe.
    pub corrupt_frame: Option<u32>,
    /// Send the haptics records of [`vibration_at`] while streaming to a
    /// client that takes haptics.
    pub vibrate: bool,
    /// Offer H.265 10-bit, and stream it to a client that decodes it unless
    /// the client asks for 8-bit.
    pub ten_bit: bool,
    /// The server's key and its paired headsets.
    pub keys: ServerKeys,
}

impl Config {
    /// Quest 2 eye size at 90 Hz and 30 Mbit/s per eye.
    #[must_use]
    pub fn new(listen: SocketAddr, keys: ServerKeys) -> Self {
        Self {
            listen,
            keys,
            udp_port: 0,
            advertised_udp_port: None,
            width: 1832,
            height: 1920,
            refresh_millihertz: 90_000,
            bitrate_bps: 30_000_000,
            parity_ratio: 0.1,
            corrupt_frame: None,
            vibrate: false,
            ten_bit: false,
        }
    }
}

/// What happened during one session.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// Per-eye fields of view from the client's Hello.
    pub eye_fovs: Option<[Fov; 2]>,
    /// Eye separation from the client's Hello, if the runtime tracked it.
    pub ipd_micrometers: Option<u32>,
    /// Frames sent per eye, left first.
    pub frames_sent: [u32; 2],
    /// Eye and frame index of every IDR frame sent.
    pub keyframes: Vec<(Eye, u32)>,
    /// Recovery requests from the client, including those a keyframe had
    /// answered already.
    pub idr_requests: Vec<(Eye, Option<u32>)>,
    /// Frame index of the corrupted left-eye frame, if one was sent.
    pub corrupted: Option<u32>,
    /// Head poses received.
    pub head_poses: u32,
    /// Controller pose records received, for either hand.
    pub controller_poses: u32,
    /// Haptics records sent.
    pub haptics_sent: u32,
    /// The codec streamed.
    pub codec: Codec,
    pub end: CloseCause,
}

/// Each eye's encoder settings for `codec`.
fn encoder_config(config: &Config, codec: Codec) -> kestrel_encode::Config {
    let frame_rate = feedback::frame_rate(config.refresh_millihertz);
    kestrel_encode::Config {
        width: config.width,
        height: config.height,
        frame_rate,
        max_frame_rate: frame_rate,
        bitrate: config.bitrate_bps,
        rate_control: RateControl::default(),
        quality_level: 0,
        codec: kestrel_encode::Codec::H265,
        bit_depth: if codec == Codec::H265TenBit {
            BitDepth::Ten
        } else {
            BitDepth::Eight
        },
        alpha_band: None,
        qp_ramp: false,
    }
}

/// H.265 10-bit where both sides have it and the client does not ask for
/// 8-bit, else H.265.
fn stream_codec(incoming: &Incoming) -> Codec {
    if incoming
        .capabilities()
        .codecs
        .contains(CodecSet::H265_10BIT)
        && incoming.hello().codec != Some(Codec::H265)
    {
        Codec::H265TenBit
    } else {
        Codec::H265
    }
}

/// A listening test server with its GPU resources.
pub struct TestServer {
    server: Server,
    config: Config,
    device: Arc<Device>,
    scenes: [EyeScene; 2],
}

impl std::fmt::Debug for TestServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestServer")
            .field("server", &self.server)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl TestServer {
    /// Opens the GPU, draws the content and starts listening.
    ///
    /// # Errors
    ///
    /// Fails without a GPU that encodes H.265 through Vulkan Video, or if
    /// the sockets cannot be bound.
    pub fn bind(config: Config) -> Result<Self, Error> {
        let device = Device::new()?;
        let scenes = [
            EyeScene::new(&device, Eye::Left, config.width, config.height)?,
            EyeScene::new(&device, Eye::Right, config.width, config.height)?,
        ];
        let mut server_config = ServerConfig::new(
            config.listen,
            Capabilities {
                codecs: if config.ten_bit {
                    CodecSet::H265 | CodecSet::H265_10BIT
                } else {
                    CodecSet::H265
                },
                fec: FecSet::REED_SOLOMON_GF16,
                tracking: TrackingSet::CONTROLLER_POSE | TrackingSet::HAPTICS,
                audio: AudioSet::empty(),
            },
            config.keys.clone(),
        );
        server_config.name = Some("kestrel-test-server".into());
        server_config.pairing_off_detail =
            "Pairing is off on this PC. Start kestrel-test-server with --pair.".into();
        server_config.udp_port = config.udp_port;
        server_config.advertised_udp_port = config.advertised_udp_port;
        server_config.min_parity_ratio = config.parity_ratio;
        server_config.max_parity_ratio = config.parity_ratio;
        Ok(Self {
            server: Server::bind(server_config)?,
            config,
            device,
            scenes,
        })
    }

    /// Turns pairing on until the returned receiver is dropped; see
    /// [`Server::accept_pairing`].
    #[must_use]
    pub fn accept_pairing(&self) -> Receiver<PairingRequest> {
        self.server.accept_pairing()
    }

    /// The TCP address clients connect to.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.server.local_addr()
    }

    #[must_use]
    pub fn udp_addr(&self) -> SocketAddr {
        self.server.udp_addr()
    }

    /// Waits for a headset and streams to it until the session ends.
    ///
    /// # Errors
    ///
    /// Fails if the session cannot start, the headset cannot decode H.265,
    /// or encoding fails.
    pub fn serve(&mut self) -> Result<Report, Error> {
        let incoming = self.server.accept()?;
        tracing::info!(
            "{} connected from {}",
            incoming
                .hello()
                .device_name
                .as_deref()
                .unwrap_or("a headset"),
            incoming.peer_addr()
        );
        let codec = stream_codec(&incoming);
        let config = &self.config;
        let (session, events) = incoming.accept(Settings {
            codec: Some(codec),
            view_size: Some(ViewSize {
                width: u16::try_from(config.width).unwrap_or(u16::MAX),
                height: u16::try_from(config.height).unwrap_or(u16::MAX),
            }),
            refresh_millihertz: Some(config.refresh_millihertz),
            bitrate_bps: Some(config.bitrate_bps),
            bitrate_mode: Some(BitrateMode::Fixed),
            microphone: None,
            ..Default::default()
        })?;
        let result = self.stream(&session, &events, codec);
        if let Err(error) = &result {
            session.end(&error.to_string());
        }
        result
    }

    /// Streams to the headset until the session ends.
    fn stream(
        &mut self,
        session: &ServerSession,
        events: &Receiver<ServerEvent>,
        codec: Codec,
    ) -> Result<Report, Error> {
        let config = &self.config;
        let encoder_config = encoder_config(config, codec);
        let queues = self.device.encode_queues().len();
        let encoders = [
            Encoder::new(Arc::clone(&self.device), 0, encoder_config)?,
            Encoder::new(Arc::clone(&self.device), 1 % queues, encoder_config)?,
        ];
        let mut stream = Stream {
            session,
            scenes: &mut self.scenes,
            encoders,
            corrupt_frame: config.corrupt_frame,
            vibrate: config.vibrate
                && session
                    .capabilities()
                    .tracking
                    .contains(TrackingSet::HAPTICS),
            next_vibration_step: 0,
            head: Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.0, 1.6, 0.0],
            },
            report: Report {
                eye_fovs: session.hello().eye_fovs,
                ipd_micrometers: session.hello().ipd_micrometers,
                frames_sent: [0; 2],
                keyframes: Vec::new(),
                idr_requests: Vec::new(),
                corrupted: None,
                head_poses: 0,
                controller_poses: 0,
                haptics_sent: 0,
                codec,
                end: CloseCause::LinkLost,
            },
        };
        let interval =
            Duration::from_nanos(1_000_000_000_000 / u64::from(config.refresh_millihertz));
        let started = Instant::now();
        let mut next = started;
        loop {
            if let Some(end) = stream.handle_events(events) {
                stream.report.end = end;
                return Ok(stream.report);
            }
            match stream
                .send_frame(started.elapsed())
                .and_then(|()| stream.vibrate(started.elapsed()))
            {
                Ok(()) => {}
                // The session ended between the event check and the send;
                // its Closed event says why.
                Err(Error::Transport(kestrel_transport::Error::SessionClosed)) => {
                    stream.report.end = events
                        .iter()
                        .find_map(|event| match event {
                            ServerEvent::Closed(cause) => Some(cause),
                            _ => None,
                        })
                        .unwrap_or(CloseCause::LinkLost);
                    return Ok(stream.report);
                }
                Err(error) => return Err(error),
            }
            next += interval;
            let now = Instant::now();
            if next > now {
                thread::sleep(next - now);
            } else {
                // Fell behind; start counting from now rather than bursting.
                next = now;
            }
        }
    }
}

struct Stream<'a> {
    session: &'a ServerSession,
    scenes: &'a mut [EyeScene; 2],
    encoders: [Encoder; 2],
    corrupt_frame: Option<u32>,
    vibrate: bool,
    next_vibration_step: u64,
    head: Pose,
    report: Report,
}

impl Stream<'_> {
    /// Applies queued events and returns why the session ended, if it did.
    fn handle_events(&mut self, events: &Receiver<ServerEvent>) -> Option<CloseCause> {
        for event in events.try_iter() {
            match event {
                ServerEvent::Input(InputRecord::HeadPose(head)) => {
                    self.head = head.pose;
                    self.report.head_poses += 1;
                }
                ServerEvent::Input(InputRecord::ControllerPose(_)) => {
                    self.report.controller_poses += 1;
                }
                ServerEvent::RecoveryRequested {
                    eye, frame_index, ..
                } => {
                    self.report.idr_requests.push((eye, frame_index));
                    if self.keyframe_follows(eye, frame_index) {
                        tracing::debug!(
                            "{eye:?} eye's request for frame {frame_index:?} was answered already"
                        );
                    } else {
                        tracing::info!(
                            "{eye:?} eye asked for a keyframe after frame {frame_index:?}"
                        );
                        self.encoders[eye as usize].request_idr();
                    }
                }
                ServerEvent::Resumed => {
                    tracing::info!("session resumed");
                    for encoder in &mut self.encoders {
                        encoder.request_idr();
                    }
                }
                ServerEvent::LinkLost => tracing::info!("link lost; waiting for the headset"),
                ServerEvent::Closed(cause) => {
                    tracing::info!("session ended: {cause:?}");
                    return Some(cause);
                }
                ServerEvent::Input(_)
                | ServerEvent::Feedback(_)
                | ServerEvent::Microphone(_)
                | ServerEvent::SettingsRequested(_)
                | ServerEvent::StartAppRequested(_) => {}
            }
        }
        None
    }

    /// Sends the haptics records of the pattern steps up to `elapsed`.
    fn vibrate(&mut self, elapsed: Duration) -> Result<(), Error> {
        if !self.vibrate {
            return Ok(());
        }
        let step = u64::try_from(elapsed.as_millis() / 100).unwrap_or(u64::MAX);
        while self.next_vibration_step <= step {
            if let Some(haptics) = vibration_at(self.next_vibration_step) {
                tracing::info!("sending {haptics:?}");
                self.session.send_haptics(&[haptics])?;
                self.report.haptics_sent += 1;
            }
            self.next_vibration_step += 1;
        }
        Ok(())
    }

    /// Whether a keyframe was sent after `frame_index`. A request for such a
    /// frame was sent before the keyframe arrived (protocol.md section 4.11).
    fn keyframe_follows(&self, eye: Eye, frame_index: Option<u32>) -> bool {
        let Some(first) = frame_index else {
            return false;
        };
        self.report
            .keyframes
            .iter()
            .rev()
            .find(|(keyframe_eye, _)| *keyframe_eye == eye)
            .is_some_and(|&(_, keyframe)| keyframe.wrapping_sub(first).cast_signed() > 0)
    }

    fn send_frame(&mut self, elapsed: Duration) -> Result<(), Error> {
        let (yaw, pitch) = yaw_pitch(self.head.orientation);
        let seconds = elapsed.as_secs_f64();
        let offset = (
            wrap(SCROLL.0 * seconds - f64::from(yaw * PIXELS_PER_RADIAN)),
            wrap(SCROLL.1 * seconds - f64::from(pitch * PIXELS_PER_RADIAN)),
        );
        let now = monotonic_ns();
        let display_time = self
            .session
            .clock_offset()
            .map_or(now.cast_signed(), |clock| clock.to_xr_time(now));
        for eye in Eye::BOTH {
            let input = self.scenes[eye as usize].render(offset)?;
            // SAFETY: `render` returned an image that is live, in
            // SHADER_READ_ONLY_OPTIMAL, owned by the compute family and
            // written by a copy that has completed. It is not written again
            // before the next `encode` call on this eye.
            let frame = unsafe { self.encoders[eye as usize].encode(&input) }?;
            let mut bitstream = frame.data;
            let corrupt = eye == Eye::Left
                && self.corrupt_frame == Some(self.report.frames_sent[eye as usize]);
            if corrupt {
                bitstream.truncate(CORRUPTION_KEEPS);
            }
            self.report.frames_sent[eye as usize] += 1;
            let keyframe = frame.frame_type == FrameType::Idr;
            let metadata = FrameMetadata {
                display_time,
                view_pose: self.head,
                fov: Fov {
                    angle_left: -0.8,
                    angle_right: 0.8,
                    angle_up: 0.85,
                    angle_down: -0.85,
                },
                flags: if keyframe {
                    FrameFlags::KEYFRAME
                } else {
                    FrameFlags::empty()
                },
                reference: None,
                foveation: None,
            };
            let index = self.session.send_frame(eye, &metadata, &bitstream)?;
            if keyframe {
                self.report.keyframes.push((eye, index));
            }
            if corrupt {
                tracing::info!("sent corrupted frame {index}");
                self.report.corrupted = Some(index);
            }
        }
        Ok(())
    }
}

/// The haptics record the vibration pattern sends at `step`, or `None` if
/// none is due. Steps are 100 ms apart, and the pattern repeats every 4 s:
/// 200 ms at 160 Hz on the left, 200 ms at the headset's frequency on the
/// right, the shortest vibration on the left, then 1 s on the right that a
/// stop record ends after 300 ms.
#[must_use]
pub fn vibration_at(step: u64) -> Option<Haptics> {
    let haptics = |hand, duration_ns, frequency_hz| Haptics {
        hand,
        duration_ns,
        frequency_hz,
        amplitude: 0.8,
    };
    match step % 40 {
        0 => Some(haptics(Hand::Left, 200_000_000, 160.0)),
        10 => Some(haptics(Hand::Right, 200_000_000, 0.0)),
        20 => Some(haptics(Hand::Left, -1, 0.0)),
        30 => Some(haptics(Hand::Right, 1_000_000_000, 0.0)),
        33 => Some(Haptics {
            amplitude: 0.0,
            ..haptics(Hand::Right, 0, 0.0)
        }),
        _ => None,
    }
}

/// Yaw about +Y and pitch about +X of an orientation built as yaw then
/// pitch, which is how the desktop client builds it.
fn yaw_pitch([x, y, z, w]: [f32; 4]) -> (f32, f32) {
    let yaw = (2.0 * (w * y + x * z)).atan2(1.0 - 2.0 * (x * x + y * y));
    let pitch = (2.0 * (w * x - y * z)).clamp(-1.0, 1.0).asin();
    (yaw, pitch.clamp(-PI / 2.0, PI / 2.0))
}

/// `value` reduced into `0..PERIOD`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rem_euclid keeps the value within 0..PERIOD"
)]
fn wrap(value: f64) -> u32 {
    value.rem_euclid(f64::from(PERIOD)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaw_and_pitch_round_trip() {
        let (yaw, pitch) = (0.4_f32, -0.25_f32);
        let (sy, cy) = (yaw / 2.0).sin_cos();
        let (sp, cp) = (pitch / 2.0).sin_cos();
        let orientation = [cy * sp, sy * cp, -sy * sp, cy * cp];
        let (got_yaw, got_pitch) = yaw_pitch(orientation);
        assert!((got_yaw - yaw).abs() < 1e-5, "{got_yaw}");
        assert!((got_pitch - pitch).abs() < 1e-5, "{got_pitch}");
    }

    #[test]
    fn vibration_pattern_covers_each_duration_kind() {
        let pattern: Vec<_> = (0..40).filter_map(vibration_at).collect();
        let durations: Vec<_> = pattern.iter().map(|haptics| haptics.duration_ns).collect();
        assert_eq!(
            durations,
            [200_000_000, 200_000_000, -1, 1_000_000_000, 0],
            "timed, timed, shortest, timed, stop"
        );
        assert_eq!(vibration_at(40), vibration_at(0));
        assert_eq!(vibration_at(1), None);
    }

    #[test]
    fn wrap_stays_within_the_period() {
        assert_eq!(wrap(-1.0), PERIOD - 1);
        assert_eq!(wrap(f64::from(PERIOD) + 3.5), 3);
    }
}
