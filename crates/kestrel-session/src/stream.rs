//! The network side: the transport session of the headset being streamed to
//! and the thread that applies its events.

use std::f32::consts::FRAC_PI_2;
use std::mem;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::num::NonZeroI64;
use std::ops::{ControlFlow, RangeInclusive};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::builder::BoolishValueParser;
use clap::{ArgAction, Parser, ValueEnum};
use kestrel_encode::{BitDepth, Limits, QpRamp, RateControl, RateControlMode};
use kestrel_foveation::Level;
use kestrel_proto::control::{
    AlphaFormat, App, AppSource, Apps, AudioSet, BitrateMode, BlendSet, Capabilities, Codec,
    CodecSet, FecSet, GazeOffset, Hello, Settings, Thousandths, TrackingSet,
};
use kestrel_proto::feedback::{FeedbackRecord, FrameTimes, frame_rate};
use kestrel_proto::frame::{AlphaBand, Foveation};
use kestrel_proto::input::{Haptics, InputRecord};
use kestrel_proto::{DEFAULT_PORT, Fov, ViewSize};
use kestrel_session_link::{
    AppList, FromSession, Headset, SessionLink, SharedServer, StreamSettings, ViewEye,
};
use kestrel_solarxr::FedDevice;
use kestrel_transport::{
    ClockOffset, Error, Eye, Incoming, Server, ServerConfig, ServerEvent, ServerKeys,
    ServerSession, keys, monotonic_ns,
};
use tracing::{debug, info, warn};

use crate::display::{Display, DisplayFile, EyeFov};
use crate::ffi::{self, HeadsetIdentity, HeadsetViews, StreamConfig};
use crate::gaze::{self, GazeFilter};
use crate::pacing::HeadsetTiming;
use crate::pose::Motion;
use crate::slimevr::{self, StateReport};
use crate::telemetry::{self, ClientTimes, FlushBuffers, LinkState, Telemetry};
use crate::{HEAD_POSES, audio, controllers, foveation, frame_pacer, microphone, recovery};

/// Eye size when the headset reports none: the Quest 2's.
const DEFAULT_EYE_SIZE: ViewSize = ViewSize {
    width: 1832,
    height: 1920,
};

/// Display rate when the headset names neither the rate it displays at
/// nor a single rate it offers.
const DEFAULT_REFRESH_MILLIHERTZ: u32 = 90_000;

/// The highest display rate the Steam Frame lists (frame.md). The stream's
/// H.265 level allows it, so the stream keeps to its level when the display
/// rate rises mid-stream.
const LEVEL_FRAME_RATE: u32 = 144;

/// Display rates a headset may name: those of the display periods its
/// display timing records may hold (protocol.md section 7).
const REFRESH_RANGE_MILLIHERTZ: RangeInclusive<u32> = 10_000..=1_000_000;

/// Longest headset name Monado's system and device names hold, in bytes,
/// leaving room for the terminating NUL.
const MAX_HEADSET_NAME_BYTES: usize = 255;

/// The vendor id SteamVR reports. The Steam Frame is the only headset the
/// client runs on with SteamVR as its runtime, so its controllers are
/// taken to be Frame controllers.
const VALVE_VENDOR_ID: u32 = 0x28de;

/// GPU time of one eye's encode at quality level 1, in picoseconds per
/// pixel: on an RX 9070 XT at p50, 2.25 to 2.27 ms in most runs at
/// 2160x2160 and 3.55 ms at 2704x2704 (results/encoder-quality.md). Level 0
/// takes about 0.4 ms less at 2160x2160, and levels 2 and 3 too long for
/// 90 Hz.
const LEVEL_1_ENCODE_PS_PER_PIXEL: u64 = 490;

/// The rate control buffer in frame intervals when the command line names
/// none. On text at 120 Hz two frames raised the lowest frame's VMAF 4K
/// from 89.5 to 94.1 without a longer send time (results/encoder-quality.md).
const RATE_BUFFER_FRAMES: u32 = 2;

/// `--qp-ramp` unless set (results/qp-ramp.md).
const QP_RAMP: u8 = 8;

/// The distance past the band, as a share of the picture, over which the QP
/// returns to rate control's.
const QP_RAMP_LENGTH: f32 = 0.25;

/// The share of each eye's width and height encoded when neither the
/// command line nor the headset names one.
const FOVEATION: Thousandths = Thousandths::ONE;
/// Distance between the eyes when the headset names none or an implausible
/// one: Monado's default, `OXR_DEBUG_IPD_MM`.
const DEFAULT_IPD_M: f32 = 0.063;

/// Distances between the eyes a headset may name, in micrometers.
const IPD_RANGE_MICROMETERS: RangeInclusive<u32> = 30_000..=100_000;

/// How long the event thread waits for an event before checking whether a
/// telemetry summary is due.
const IDLE_POLL: Duration = Duration::from_millis(500);
/// How often the event thread checks for a headset while none streams.
const ACCEPT_POLL: Duration = Duration::from_millis(20);

/// Most apps the headset is told it can start.
const MAX_APPS: usize = 200;

/// Longest app name and id the headset is told, in bytes. With
/// [`MAX_APPS`] apps, `Apps` stays well within a control frame.
const MAX_APP_TEXT: usize = 120;
/// Recovery requests kept per eye while no frame is encoded. A newer
/// request names the same or a later reference, so the oldest can go.
const MAX_PENDING_REQUESTS: usize = 64;
/// How often the left eye's band center is logged at debug level.
const GAZE_LOG_INTERVAL_NS: i64 = 1_000_000_000;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "KestrelVR session: Monado's OpenXR service streaming to one headset"
)]
#[allow(clippy::struct_excessive_bools)]
struct Args {
    /// TCP address headsets connect to. UDP binds the same IP. Ignored when
    /// kestrel-server passes its listener.
    #[arg(long, env = "KESTREL_LISTEN", default_value_t = SocketAddr::from((Ipv4Addr::UNSPECIFIED, DEFAULT_PORT)))]
    listen: SocketAddr,
    /// UDP port to bind; 0 picks a free one.
    #[arg(long, env = "KESTREL_UDP_PORT", default_value_t = 0)]
    udp_port: u16,
    /// UDP port named to headsets instead of the bound one, for port
    /// forwarding or relays.
    #[arg(long, env = "KESTREL_ADVERTISE_UDP_PORT")]
    advertise_udp_port: Option<u16>,
    /// Server name shown on the headset.
    #[arg(long, env = "KESTREL_NAME", default_value = "kestrel-session")]
    name: String,
    /// Pad every frame with filler data to the size the bitrate allows, as
    /// game content fills it, for transport tests with light content.
    #[arg(long, env = "KESTREL_PAD_FRAMES")]
    pad_frames: bool,
    /// Each eye's bitrate in Mbit/s in fixed mode, or the most the
    /// congestion controller allows in adaptive mode [default: two thirds
    /// of a megabit per frame at the rate the stream starts at, 60 at 90 Hz].
    #[arg(long, env = "KESTREL_BITRATE")]
    bitrate: Option<u32>,
    /// Whether each eye's bitrate follows the congestion controller or
    /// stays at --bitrate.
    #[arg(long, env = "KESTREL_BITRATE_MODE", value_enum, default_value_t = RateMode::Adaptive)]
    bitrate_mode: RateMode,
    /// Each eye's least bitrate in Mbit/s in adaptive mode [default: 10].
    #[arg(long, env = "KESTREL_MIN_BITRATE")]
    min_bitrate: Option<u32>,
    /// Share of the frame interval, 0 to 1, over which a frame of the
    /// bitrate's per-frame size is sent; 0 sends each frame at once
    /// [default: 0.25].
    #[arg(long, env = "KESTREL_PACING")]
    pacing: Option<f32>,
    /// Least parity shards per data shard, 0 to 1 [default: 0.1].
    #[arg(long, env = "KESTREL_MIN_PARITY")]
    min_parity: Option<f32>,
    /// Most parity shards per data shard, 0 to 1 [default: 0.1]. Parity
    /// follows the loss the headset reports between the two; equal values
    /// fix it.
    #[arg(long, env = "KESTREL_MAX_PARITY")]
    max_parity: Option<f32>,
    /// Stream the headset's microphone to the "KestrelVR headset
    /// microphone" source. kestrel-server turns it on and off during the
    /// session as its microphone setting changes.
    #[arg(
        long,
        env = "KESTREL_MICROPHONE",
        action = ArgAction::SetTrue,
        value_parser = BoolishValueParser::new()
    )]
    microphone: bool,
    /// The headset eye the VR View shows (docs/view.md). kestrel-server
    /// changes it during the session as its view-eye setting changes.
    #[arg(long, env = "KESTREL_VIEW_EYE", value_enum, default_value_t = ViewEyeArg::Left)]
    view_eye: ViewEyeArg,
    /// Give apps hand tracking from the hand joints the headset sends with
    /// its controllers. kestrel-server turns it on and off during the
    /// session as its finger-tracking setting changes.
    #[arg(
        long,
        env = "KESTREL_FINGER_TRACKING",
        action = ArgAction::SetTrue,
        value_parser = BoolishValueParser::new()
    )]
    finger_tracking: bool,
    /// The encoder's quality level, from 0 to the driver's most less one.
    /// Higher levels may take more GPU time per frame. Without it, level 1
    /// where both eyes' encode fits in half the frame interval, else 0.
    #[arg(long, env = "KESTREL_QUALITY_LEVEL")]
    quality_level: Option<u32>,
    /// Constant or variable bitrate. With vbr, --bitrate is each eye's
    /// average and --vbr-peak times it the most.
    #[arg(long, env = "KESTREL_RATE_CONTROL", value_enum, default_value_t = RateControlArg::Cbr)]
    rate_control: RateControlArg,
    /// The most bitrate as a multiple of the average with
    /// --rate-control vbr, from 1 to 10.
    #[arg(long, env = "KESTREL_VBR_PEAK", default_value_t = 2.0, value_parser = parse_vbr_peak)]
    vbr_peak: f32,
    /// Size of the encoder's rate control buffer in frame intervals.
    #[arg(long, env = "KESTREL_RATE_BUFFER", default_value_t = RATE_BUFFER_FRAMES, value_parser = clap::value_parser!(u32).range(1..))]
    rate_buffer: u32,
    /// Encode each eye at this share of its width and height, 0.5 to 1,
    /// through the foveation warp. `light` is 0.8, `medium` 0.75, `strong` 0.7 and
    /// `off` encodes the whole eye. A headset of protocol 1.6 or later can
    /// ask for another share [default: off].
    #[arg(long, env = "KESTREL_FOVEATION", value_parser = parse_foveation)]
    foveation: Option<Thousandths>,
    /// Stream H.265 10-bit to a headset that leaves the bit depth to the PC,
    /// where the GPU encodes Main 10 and the headset shows it. A headset can
    /// ask for either bit depth.
    #[arg(
        long,
        env = "KESTREL_TEN_BIT",
        default_value_t = true,
        action = ArgAction::Set,
        value_parser = BoolishValueParser::new()
    )]
    ten_bit: bool,
    /// How far a foveated H.265 frame's QP drops inside its full-resolution
    /// band, from 0 to 20, so that more of the bitrate goes to where the eye
    /// looks. 0 leaves every block to rate control.
    #[arg(long, env = "KESTREL_QP_RAMP", default_value_t = QP_RAMP, value_parser = clap::value_parser!(u8).range(..=20))]
    qp_ramp: u8,
    /// The same for a foveated AV1 frame. It is off unless set, because it
    /// made the largest frames of content below the bitrate larger.
    #[arg(long, env = "KESTREL_AV1_QP_RAMP", default_value_t = 0, value_parser = clap::value_parser!(u8).range(..=20))]
    av1_qp_ramp: u8,
}

/// `--view-eye`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ViewEyeArg {
    Left,
    Right,
}

/// `--rate-control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum RateControlArg {
    Cbr,
    Vbr,
}

fn parse_foveation(value: &str) -> Result<Thousandths, String> {
    if value == "off" {
        return Ok(Thousandths::ONE);
    }
    if let Some(level) = Level::from_name(value) {
        return Ok(Thousandths(level.thousandths()));
    }
    let share: f32 = value
        .parse()
        .map_err(|_| format!("`{value}` is not off, light, medium, strong or a number"))?;
    let least = foveation::LEAST_SHARE.ratio();
    if (least..=1.0).contains(&share) {
        Ok(Thousandths::from_ratio(share))
    } else {
        Err(format!("{share} is outside {least} to 1"))
    }
}

fn parse_vbr_peak(value: &str) -> Result<f32, String> {
    let peak: f32 = value
        .parse()
        .map_err(|_| format!("`{value}` is not a number"))?;
    if (1.0..=10.0).contains(&peak) {
        Ok(peak)
    } else {
        Err(format!("{peak} is outside 1 to 10"))
    }
}

impl Args {
    fn rate_control(&self) -> RateControl {
        let mode = match self.rate_control {
            RateControlArg::Cbr => RateControlMode::Cbr,
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the peak is between 1 and 10"
            )]
            RateControlArg::Vbr => RateControlMode::Vbr {
                peak_percent: (self.vbr_peak * 100.0).round() as u32,
            },
        };
        RateControl {
            mode,
            buffer_frames: self.rate_buffer,
        }
    }
}

/// `--bitrate-mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum RateMode {
    Adaptive,
    Fixed,
}

/// What the stream is set up with: the command line's settings and what
/// the GPU's encoder takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct StreamOptions {
    /// See `--pad-frames`.
    pub pad_frames: bool,
    /// Each eye's bitrate: the most in adaptive mode. `None` takes
    /// [`default_bitrate_bps`] at the frame rate the stream starts at.
    pub bitrate_bps: Option<u64>,
    pub bitrate_mode: BitrateMode,
    /// See `--microphone`.
    pub microphone: bool,
    /// See `--view-eye`.
    pub view_eye: ViewEye,
    /// See `--finger-tracking`.
    pub finger_tracking: bool,
    /// See `--rate-control`, `--vbr-peak` and `--rate-buffer`.
    pub rate_control: RateControl,
    /// See `--quality-level`. `None` takes [`default_quality_level`], held
    /// to the highest level in `encoder_limits`.
    pub quality_level: Option<u32>,
    /// The sizes the encoder takes, which hold the eye size the headset
    /// asks for. `None` holds it to nothing.
    pub encoder_limits: Option<Limits>,
    /// See `--foveation`. [`Thousandths::ONE`] is off.
    pub foveation: Thousandths,
    /// See `--ten-bit`.
    pub ten_bit: bool,
    /// See `--qp-ramp`.
    pub qp_ramp: u8,
    /// See `--av1-qp-ramp`.
    pub av1_qp_ramp: u8,
}

impl StreamOptions {
    /// Each eye's bitrate for a stream that starts at `frame_rate`.
    fn bitrate_at(&self, frame_rate: u32) -> u64 {
        self.bitrate_bps
            .unwrap_or_else(|| default_bitrate_bps(frame_rate))
    }

    /// The most each eye's bitrate can become during a stream: `--bitrate`,
    /// or without it the most a headset asks for. The encoder's level is
    /// chosen for it.
    fn most_bitrate(&self) -> u64 {
        self.bitrate_bps.unwrap_or(MOST_ASKED_BITRATE_BPS)
    }

    /// The encoder's quality level for `width` by `height` pictures at
    /// `frame_rate`.
    fn quality_level(&self, width: u32, height: u32, frame_rate: u32) -> u32 {
        self.quality_level.unwrap_or_else(|| {
            let level = default_quality_level(width, height, frame_rate);
            self.encoder_limits
                .map_or(level, |limits| level.min(limits.highest_quality_level()))
        })
    }

    /// What the eye size and the foveated picture size are rounded down to:
    /// [`Limits::picture_multiple`], since a headset may ask for AV1, which
    /// cannot crop.
    fn picture_multiple(&self) -> (u32, u32) {
        self.encoder_limits
            .map_or((2, 2), |limits| limits.picture_multiple())
    }
}

/// Level 1 if both eyes' encode at level 1 takes at most half the frame
/// interval, else level 0. The other half is for the game, which renders
/// on the same GPU. The estimate comes from the quality benchmark and is
/// below what a game session measured: at 2704x2704 and 120 Hz it puts an
/// eye at 3.6 ms, and the session took 5.67 ms p50 and 8.41 ms p99 per eye
/// and ran at 100.9 fps.
fn default_quality_level(width: u32, height: u32, frame_rate: u32) -> u32 {
    let both_eyes_ps = 2 * u64::from(width) * u64::from(height) * LEVEL_1_ENCODE_PS_PER_PIXEL;
    let frame_ps = 1_000_000_000_000 / u64::from(frame_rate.max(1));
    u32::from(both_eyes_ps <= frame_ps / 2)
}

/// Each eye's bitrate at `frame_rate` when the command line names none: two
/// thirds of a megabit per frame, so 60 Mbit/s at 90 Hz and 80 Mbit/s at
/// 120 Hz. A frame then takes as long to send at every rate. With quality
/// level 1 and a 2-frame buffer, text scored a VMAF 4K mean of 98.0 at
/// 80 Mbit/s and 120 Hz (results/encoder-quality.md).
fn default_bitrate_bps(frame_rate: u32) -> u64 {
    u64::from(frame_rate) * 2_000_000 / 3
}

/// The most a headset asks for: the top of its lobby's bitrate stepper and
/// of kestrel-server's `bitrate` setting.
const MOST_ASKED_BITRATE_BPS: u64 = 200_000_000;

impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            pad_frames: false,
            bitrate_bps: None,
            bitrate_mode: BitrateMode::Adaptive,
            microphone: false,
            view_eye: ViewEye::Left,
            finger_tracking: false,
            rate_control: RateControl {
                mode: RateControlMode::Cbr,
                buffer_frames: RATE_BUFFER_FRAMES,
            },
            quality_level: None,
            encoder_limits: None,
            foveation: FOVEATION,
            ten_bit: true,
            qp_ramp: QP_RAMP,
            av1_qp_ramp: 0,
        }
    }
}

/// The server headsets connect to, and the link to kestrel-server if it
/// started this process.
#[derive(Debug)]
pub struct Listening {
    pub server: SharedServer,
    pub link: Option<Arc<SessionLink>>,
}

/// Binds the server headsets connect to, as the command line or the
/// environment says, offering the audio streams in `audio` and the codecs
/// an encoder with `encoder_limits` takes. When kestrel-server started the
/// process, the server accepts on the daemon's listener and the daemon
/// handles pairing.
///
/// # Errors
///
/// Fails if the sockets cannot be bound or the daemon's descriptors cannot
/// be used.
pub fn bind(audio: AudioSet, encoder_limits: Limits) -> Result<(Listening, StreamOptions)> {
    let keys = ServerKeys::open(&keys::default_dir()?)?;
    let linked = SessionLink::from_env().context("cannot use the sockets kestrel-server passed")?;
    let args = Args::parse();
    let codecs = pc_codecs(&encoder_limits);
    let listening = bind_with(&args, keys, audio, codecs, linked)?;
    Ok((
        listening,
        StreamOptions {
            pad_frames: args.pad_frames,
            bitrate_bps: args.bitrate.map(|mbps| u64::from(mbps) * 1_000_000),
            bitrate_mode: match args.bitrate_mode {
                RateMode::Adaptive => BitrateMode::Adaptive,
                RateMode::Fixed => BitrateMode::Fixed,
            },
            microphone: args.microphone,
            view_eye: match args.view_eye {
                ViewEyeArg::Left => ViewEye::Left,
                ViewEyeArg::Right => ViewEye::Right,
            },
            finger_tracking: args.finger_tracking,
            rate_control: args.rate_control(),
            quality_level: args.quality_level,
            encoder_limits: Some(encoder_limits),
            foveation: args.foveation.unwrap_or(FOVEATION),
            ten_bit: args.ten_bit,
            qp_ramp: args.qp_ramp,
            av1_qp_ramp: args.av1_qp_ramp,
        },
    ))
}

/// The codecs the PC streams: H.265, and H.265 10-bit, AV1 and AV1 10-bit
/// where the encoder takes them.
fn pc_codecs(limits: &Limits) -> CodecSet {
    if !limits.ten_bit() {
        info!("the GPU does not encode H.265 Main 10; streaming 8-bit H.265 only");
    }
    [
        (true, CodecSet::H265),
        (limits.ten_bit(), CodecSet::H265_10BIT),
        (limits.av1(), CodecSet::AV1),
        (limits.av1_ten_bit(), CodecSet::AV1_10BIT),
    ]
    .into_iter()
    .filter(|(encodes, _)| *encodes)
    .fold(CodecSet::empty(), |codecs, (_, codec)| codecs | codec)
}

fn bind_with(
    args: &Args,
    keys: ServerKeys,
    audio: AudioSet,
    codecs: CodecSet,
    linked: Option<(TcpListener, Arc<SessionLink>)>,
) -> Result<Listening> {
    let mut config = server_config(args.listen, keys);
    config.name = Some(args.name.clone());
    config.capabilities.audio = audio;
    config.capabilities.codecs = codecs;
    config.udp_port = args.udp_port;
    config.advertised_udp_port = args.advertise_udp_port;
    if let Some(min_bitrate) = args.min_bitrate {
        config.min_bitrate_bps = u64::from(min_bitrate) * 1_000_000;
    }
    if let Some(pacing) = args.pacing {
        config.pacing = pacing;
    }
    if let Some(min_parity) = args.min_parity {
        config.min_parity_ratio = min_parity;
    }
    if let Some(max_parity) = args.max_parity {
        config.max_parity_ratio = max_parity;
    }
    let (server, link) = if let Some((listener, link)) = linked {
        config.pairing_off_detail = "Pairing is off on this PC. Open the KestrelVR Dashboard \
                                     there or run kestrel pair, then try again."
            .into();
        let server = Server::from_listener(listener, config).with_context(|| {
            format!("cannot bind UDP port {} for kestrel-server", args.udp_port)
        })?;
        (server, Some(link))
    } else {
        let server = Server::bind(config).with_context(|| {
            format!(
                "cannot listen on {} and UDP port {}",
                args.listen, args.udp_port
            )
        })?;
        (server, None)
    };
    if let Some(port) = args.advertise_udp_port {
        info!("naming UDP port {port} to headsets");
    }
    let server = Arc::new(Mutex::new(server));
    if let Some(link) = &link {
        link.serve_pairing(Arc::clone(&server))
            .context("cannot start the pairing thread")?;
    }
    Ok(Listening { server, link })
}

fn server_config(listen: SocketAddr, keys: ServerKeys) -> ServerConfig {
    let mut config = ServerConfig::new(
        listen,
        Capabilities {
            codecs: CodecSet::H265,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: TrackingSet::all(),
            audio: AudioSet::empty(),
        },
        keys,
    );
    config.pairing_off_detail =
        "Pairing needs kestrel-server on this PC. Start it and run kestrel pair.".into();
    config
}

/// The runtime's stream: serves one headset after another for as long as
/// Monado runs.
#[derive(Debug)]
pub struct Stream {
    state: Arc<StreamState>,
}

/// What the client asked of one eye's next frame.
#[derive(Debug, Default)]
pub struct Wanted {
    /// The client resumed the session, so the frame must be a keyframe.
    pub keyframe: bool,
    /// Recovery requests, oldest first.
    pub requests: Vec<recovery::Request>,
}

impl Wanted {
    fn push_request(&mut self, request: recovery::Request) {
        if self.requests.len() == MAX_PENDING_REQUESTS {
            self.requests.remove(0);
        }
        self.requests.push(request);
    }
}

#[derive(Debug)]
struct StreamState {
    server: SharedServer,
    link: Option<Arc<SessionLink>>,
    /// Monado's display, which its HMD and compositor keep while the
    /// process runs.
    config: StreamConfig,
    /// The name and vendor id Monado's system has, like `config`.
    identity: HeadsetIdentity,
    /// The fields of view and IPD Monado's system has, like `config`.
    views: HeadsetViews,
    /// The options from the command line. kestrel-server's settings replace
    /// some of them for each headset.
    options: StreamOptions,
    display_file: Option<DisplayFile>,
    /// The headset's connection, while one streams or its link is lost.
    connection: RwLock<Option<Arc<Connection>>>,
    /// Whether the active connection's link is currently up.
    link_up: AtomicBool,
    /// Optional process-wide atomic mirror for `is_head_tracked`.
    link_up_mirror: Option<&'static AtomicBool>,
    /// Apps connected to Monado.
    apps: AtomicU32,
    /// The process is ending on Monado's request.
    ending: AtomicBool,
    /// The SlimeVR client's state as kestrel-server last heard it.
    slimevr: Mutex<StateReport>,
}

impl Drop for StreamState {
    fn drop(&mut self) {
        self.set_link_up(false);
    }
}

/// The apps a headset was last told it can start.
#[derive(Debug)]
struct SentApps {
    list: Arc<AppList>,
    /// The number of running apps it was told.
    running: u32,
}

/// One headset's connection, and what the encoders and the event thread
/// share for it.
#[derive(Debug)]
pub struct Connection {
    session: ServerSession,
    link: Option<Arc<SessionLink>>,
    /// Monado's eye size, at the display rate this headset started at.
    config: StreamConfig,
    /// The options this headset started with, with the bitrate for its
    /// display rate.
    options: StreamOptions,
    /// The encoded picture's width and height.
    picture: (u32, u32),
    /// The alpha band below each picture, for a headset that shows the room
    /// behind alpha-blended frames where apps were offered alpha blending.
    alpha: Option<AlphaFormat>,
    /// The headset is reachable. Frames are not encoded while it is away.
    link_up: AtomicBool,
    /// What the client asked of each eye's next frame.
    wanted: [Mutex<Wanted>; 2],
    /// Whether the headset was last told to stream its microphone.
    microphone: AtomicBool,
    /// What the headset was last told about the apps it can start.
    apps_sent: Mutex<Option<SentApps>>,
    telemetry: Mutex<Telemetry>,
    gaze: Mutex<Gaze>,
    /// Why the stream cannot go on, for the headset. The event thread ends
    /// the connection for it.
    failure: OnceLock<String>,
}

/// The headset's gaze, and what the frames last did with it.
#[derive(Debug, Default)]
struct Gaze {
    filter: GazeFilter,
    /// Whether the last frame's band followed the eyes, as kestrel-server
    /// was last told.
    follows_eyes: bool,
    /// When the left eye's band center was last logged, in server ns.
    logged_ns: i64,
}

impl Stream {
    /// Sets up Monado's display from `display`, the last headset's, and
    /// starts the event thread, which accepts headsets on the server one
    /// after another and saves each one's display to `display_file`. The
    /// thread calls `stop` if the server fails. The session's state goes to
    /// kestrel-server over the link, if there is one.
    ///
    /// # Errors
    ///
    /// Fails if the event thread cannot start.
    #[cfg(test)]
    pub fn start(
        listening: Listening,
        options: StreamOptions,
        display: &Display,
        display_file: Option<DisplayFile>,
        stop: fn(),
    ) -> Result<Self> {
        Self::start_inner(listening, options, display, display_file, stop, None)
    }

    pub fn start_mirrored(
        listening: Listening,
        options: StreamOptions,
        display: &Display,
        display_file: Option<DisplayFile>,
        stop: fn(),
        link_up_mirror: &'static AtomicBool,
    ) -> Result<Self> {
        Self::start_inner(
            listening,
            options,
            display,
            display_file,
            stop,
            Some(link_up_mirror),
        )
    }

    fn start_inner(
        listening: Listening,
        options: StreamOptions,
        display: &Display,
        display_file: Option<DisplayFile>,
        stop: fn(),
        link_up_mirror: Option<&'static AtomicBool>,
    ) -> Result<Self> {
        let Listening { server, link } = listening;
        let (config, identity) = monado_display(display, options);
        let views = headset_views(display);
        info!(
            "apps see {}x{} per eye at {} Hz",
            config.eye_width,
            config.eye_height,
            f64::from(config.refresh_millihertz) / 1000.0
        );
        {
            let server = server.lock().unwrap_or_else(PoisonError::into_inner);
            info!(
                "waiting for headsets on {} (UDP {})",
                server.local_addr(),
                server.udp_addr()
            );
        }
        frame_pacer().set_stream_rate(config.refresh_millihertz);
        report(link.as_deref(), &FromSession::Waiting);
        if let Some(mirror) = link_up_mirror {
            mirror.store(false, Ordering::Relaxed);
        }
        let state = Arc::new(StreamState {
            server,
            link,
            config,
            identity,
            views,
            options,
            display_file,
            connection: RwLock::new(None),
            link_up: AtomicBool::new(false),
            link_up_mirror,
            ending: AtomicBool::new(false),
            apps: AtomicU32::new(0),
            slimevr: Mutex::new(StateReport::default()),
        });
        state.report_slimevr();
        state.follow_finger_tracking();
        thread::Builder::new()
            .name("kestrel-events".into())
            .spawn({
                let state = Arc::downgrade(&state);
                move || {
                    if serve_headsets(&state).is_break() {
                        stop();
                    }
                }
            })
            .context("cannot start the event thread")?;
        Ok(Self { state })
    }

    pub fn config(&self) -> StreamConfig {
        self.state.config
    }

    pub fn identity(&self) -> HeadsetIdentity {
        self.state.identity.clone()
    }

    /// The eye the VR View shows. One atomic load, for every frame.
    pub fn view_eye(&self) -> ViewEye {
        view_eye(self.state.link.as_deref(), self.state.options)
    }

    pub fn views(&self) -> HeadsetViews {
        self.state.views
    }

    /// The current headset's connection. The first frame of each eye sent
    /// to a new one must be a keyframe.
    pub fn connection(&self) -> Option<Arc<Connection>> {
        self.state.connection()
    }

    /// Whether a headset is connected and reachable.
    pub fn is_link_up(&self) -> bool {
        self.state.link_up.load(Ordering::Relaxed)
    }

    /// Sends a vibration to the headset, if one is reachable and takes
    /// haptics.
    pub fn send_haptics(&self, haptics: &Haptics) {
        if let Some(connection) = self.connection() {
            connection.send_haptics(haptics);
        }
    }

    /// Tells kestrel-server how many apps are connected to Monado.
    pub fn report_apps(&self, count: u32) {
        self.state.apps.store(count, Ordering::Relaxed);
        report(self.state.link.as_deref(), &FromSession::Apps { count });
    }

    /// Marks the end as Monado's and closes the headset's connection.
    pub fn end(&self) {
        self.state.ending.store(true, Ordering::Relaxed);
        self.state.set_link_up(false);
        self.state
            .connection
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

impl StreamState {
    fn set_link_up(&self, up: bool) {
        self.link_up.store(up, Ordering::Relaxed);
        if let Some(mirror) = self.link_up_mirror {
            mirror.store(up, Ordering::Relaxed);
        }
    }

    fn connection(&self) -> Option<Arc<Connection>> {
        self.connection
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The command line's options with kestrel-server's settings for the
    /// next headset.
    fn options(&self) -> StreamOptions {
        let Some(defaults) = self.link.as_deref().and_then(SessionLink::stream_defaults) else {
            return self.options;
        };
        let foveation = parse_foveation(&defaults.foveation).unwrap_or_else(|error| {
            warn!(
                "kestrel-server sent foveation {:?}: {error}",
                defaults.foveation
            );
            self.options.foveation
        });
        StreamOptions {
            bitrate_bps: defaults
                .bitrate_mbps
                .map(|mbps| u64::from(mbps) * 1_000_000),
            foveation,
            ten_bit: defaults.ten_bit,
            ..self.options
        }
    }

    /// Starts streaming to `incoming` with `codec` at Monado's eye size and
    /// the headset's display rate, and returns the connection's events.
    fn connect(&self, incoming: Incoming, codec: Codec) -> Result<Receiver<ServerEvent>> {
        let options = self.options();
        let display = Display::of(incoming.hello());
        let refresh_millihertz = display
            .refresh_millihertz
            .unwrap_or(self.config.refresh_millihertz);
        let config = StreamConfig {
            refresh_millihertz,
            ..self.config
        };
        let foveation = foveation::share(incoming.hello(), options.foveation);
        let picture = round_down(
            foveation::picture_size((config.eye_width, config.eye_height), foveation),
            options.picture_multiple(),
        );
        let picture = if alpha_for(alpha_band(&config, picture), incoming.hello()).is_some() {
            fit_alpha_band(picture, options.picture_multiple())
        } else {
            picture
        };
        let alpha = alpha_for(alpha_band(&config, picture), incoming.hello());
        let microphone = wants_microphone(self.link.as_deref(), self.options);
        if let Some(link) = &self.link {
            link.take_disconnect();
        }
        frame_pacer().set_stream_rate(refresh_millihertz);
        controllers().set_steam_frame(display.vendor_id == Some(VALVE_VENDOR_ID));
        let (session, events) = start_streaming(
            incoming,
            &config,
            Encoding {
                options,
                foveation,
                picture,
                codec,
                alpha,
            },
            microphone,
            self.link.as_deref(),
        )?;
        let microphone = AtomicBool::new(
            microphone && session.capabilities().audio.contains(AudioSet::MICROPHONE),
        );
        *self
            .connection
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(Connection {
            session,
            link: self.link.clone(),
            config,
            options,
            picture,
            alpha,
            link_up: AtomicBool::new(true),
            wanted: Default::default(),
            microphone,
            apps_sent: Mutex::new(None),
            telemetry: Mutex::new(Telemetry::new(monotonic_ns())),
            gaze: Mutex::default(),
            failure: OnceLock::new(),
        }));
        self.set_link_up(true);
        self.remember(&display);
        Ok(events)
    }

    /// Saves the headset's display for the next start of the process, and
    /// tells kestrel-server if Monado's display differs from it.
    fn remember(&self, display: &Display) {
        let (config, identity) = monado_display(display, self.options);
        let differs = (config.eye_width, config.eye_height, config.alpha_blend)
            != (
                self.config.eye_width,
                self.config.eye_height,
                self.config.alpha_blend,
            )
            || identity != self.identity
            || headset_views(display) != self.views;
        if differs {
            info!(
                "apps see another headset's display, name or views; the session takes this headset's \
                 {}x{} per eye when it starts again",
                config.eye_width, config.eye_height
            );
            report(self.link.as_deref(), &FromSession::DisplayChanged);
        }
        if let Some(file) = &self.display_file
            && let Err(error) = file.save(display)
        {
            warn!("{error:#}");
        }
    }

    /// Ends the headset's connection: Monado sees no headset until the next
    /// one connects.
    fn disconnected(&self) {
        self.set_link_up(false);
        self.connection
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        controllers().forget_hands();
        slimevr::feed_untracked();
        info!("waiting for the next headset");
        report(self.link.as_deref(), &FromSession::Waiting);
    }

    /// Tells kestrel-server the SlimeVR client's state if it changed.
    fn report_slimevr(&self) {
        let due = self
            .slimevr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .due(Instant::now());
        if let Some(message) = due {
            report(self.link.as_deref(), &message);
        }
    }

    /// Gives apps the hand joints or stops, when kestrel-server has changed
    /// the setting.
    fn follow_finger_tracking(&self) {
        let wanted = wants_finger_tracking(self.link.as_deref(), self.options);
        let mut controllers = controllers();
        if controllers.finger_tracking() != wanted {
            controllers.set_finger_tracking(wanted);
            info!("finger tracking is {}", if wanted { "on" } else { "off" });
        }
    }
}

impl Connection {
    pub fn session(&self) -> &ServerSession {
        &self.session
    }

    pub fn is_link_up(&self) -> bool {
        self.link_up.load(Ordering::Relaxed)
    }

    /// Ends the connection because `eye` has no encoder, and tells the
    /// headset so.
    pub fn encoder_failed(&self, eye: Eye) {
        let eye = match eye {
            Eye::Left => "left",
            Eye::Right => "right",
        };
        let codec = self.session.settings().codec.map_or("video", codec_name);
        let (width, height) = self.picture;
        let _ = self.failure.set(format!(
            "the PC cannot encode {codec} at {width}x{height} for the {eye} eye. Choose another \
             codec or a lower eye resolution in Settings"
        ));
    }

    /// Encoder settings for each eye at the most bitrate and the rate the
    /// connection started at, in its codec. The quality level stays when
    /// the display rate changes, since the encoder's session parameters
    /// were created for it.
    pub fn encoder_config(&self) -> kestrel_encode::Config {
        let (width, height) = self.picture;
        let frame_rate = frame_rate(self.config.refresh_millihertz);
        let codec = self.session.settings().codec;
        kestrel_encode::Config {
            width,
            height,
            frame_rate,
            max_frame_rate: frame_rate.max(LEVEL_FRAME_RATE),
            bitrate: self.options.most_bitrate(),
            rate_control: self.options.rate_control,
            quality_level: self.options.quality_level(width, height, frame_rate),
            codec: match codec {
                Some(Codec::Av1 | Codec::Av1TenBit) => kestrel_encode::Codec::Av1,
                _ => kestrel_encode::Codec::H265,
            },
            bit_depth: match codec {
                Some(Codec::H265TenBit | Codec::Av1TenBit) => BitDepth::Ten,
                _ => BitDepth::Eight,
            },
            alpha_band: self.alpha.and_then(|alpha| alpha.band(width)).map(|band| {
                kestrel_encode::AlphaBand {
                    scale: band.scale,
                    top: band.top,
                    rows: band.rows,
                }
            }),
            qp_ramp: self.qp_ramp_most() > 0,
        }
    }

    /// How far the QP drops inside the band of this stream's frames: `--qp-ramp`
    /// or `--av1-qp-ramp` in a foveated stream on a GPU whose encoder for the
    /// codec takes a ramp, else 0.
    fn qp_ramp_most(&self) -> u8 {
        if self.picture == (self.config.eye_width, self.config.eye_height) {
            return 0;
        }
        let limits = self.options.encoder_limits;
        match self.session.settings().codec {
            Some(Codec::H265 | Codec::H265TenBit) if limits.is_some_and(|l| l.qp_ramp()) => {
                self.options.qp_ramp
            }
            Some(Codec::Av1 | Codec::Av1TenBit) if limits.is_some_and(|l| l.av1_qp_ramp()) => {
                self.options.av1_qp_ramp
            }
            _ => 0,
        }
    }

    /// The QP ramp of a frame encoded through `warp`.
    pub fn qp_ramp(&self, warp: Option<&Foveation>) -> Option<QpRamp> {
        let most = self.qp_ramp_most();
        let warp = warp.filter(|_| most > 0)?;
        Some(QpRamp::around_band(warp, QP_RAMP_LENGTH, most))
    }

    /// The warp of `eye`'s frame with `fov`, displayed at server time
    /// `display_time_ns`: for the encoder, and for the frame's metadata. The
    /// band looks where the headset's gaze does, or along the fixed gaze it
    /// chose.
    pub fn foveation(
        &self,
        eye: Eye,
        fov: &Fov,
        display_time_ns: u64,
    ) -> (Option<Foveation>, Option<Foveation>) {
        let size = (self.config.eye_width, self.config.eye_height);
        if self.picture == size {
            return (None, None);
        }
        let settings = self.session.settings();
        let fixed = settings.fixed_gaze.unwrap_or_default().radians();
        let fovea = settings.fovea.map_or(
            f32::from(kestrel_foveation::DEFAULT_FOVEA) / 1000.0,
            Thousandths::ratio,
        );
        let at_ns = display_time_ns.cast_signed();
        let (looked, should_log, follows_changed) = {
            let mut gaze = self.gaze();
            let looked = gaze.filter.at(at_ns, fixed);
            let should_log = eye == Eye::Left && at_ns - gaze.logged_ns >= GAZE_LOG_INTERVAL_NS;
            if should_log {
                gaze.logged_ns = at_ns;
            }
            let follows_changed = gaze.follows_eyes != looked.follows_eyes;
            if follows_changed {
                gaze.follows_eyes = looked.follows_eyes;
            }
            (looked, should_log, follows_changed)
        };
        let warp = foveation::warp(
            size,
            self.picture,
            fov,
            gaze::direction_of(looked.angles),
            fovea,
        );
        if should_log {
            debug!(
                "the left eye's band is centered at ({:.3}, {:.3}), {}",
                warp.x.center,
                warp.y.center,
                if looked.follows_eyes {
                    "following the eyes"
                } else {
                    "on the fixed gaze"
                }
            );
        }
        if follows_changed {
            if looked.follows_eyes {
                info!("foveation follows the headset's gaze");
            } else {
                info!("foveation holds the fixed gaze; the headset's gaze stopped coming");
            }
            report(
                self.link.as_deref(),
                &FromSession::Settings(self.stream_settings(&settings)),
            );
        }
        (Some(warp), Some(warp))
    }

    /// The size every frame is padded to with `--pad-frames`: the share of
    /// one frame of `bitrate` at `frame_rate`, the encoder's settings now.
    pub fn padded_frame_size(&self, bitrate: u64, frame_rate: u32) -> Option<usize> {
        let frame_rate = u64::from(frame_rate.max(1));
        self.options
            .pad_frames
            .then(|| usize::try_from(bitrate / 8 / frame_rate).unwrap_or(usize::MAX))
    }

    /// What the client asked of the next frame of `eye` since the last
    /// call.
    pub fn take_wanted(&self, eye: Eye) -> Wanted {
        mem::take(
            &mut *self.wanted[eye as usize]
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    pub fn telemetry(&self) -> MutexGuard<'_, Telemetry> {
        self.telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn gaze(&self) -> MutexGuard<'_, Gaze> {
        self.gaze.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends a vibration to the headset, if it is reachable and takes
    /// haptics.
    fn send_haptics(&self, haptics: &Haptics) {
        if !self.is_link_up()
            || !self
                .session
                .capabilities()
                .tracking
                .contains(TrackingSet::HAPTICS)
        {
            return;
        }
        debug!("haptics from the app: {haptics:?}");
        if let Err(error) = self.session.send_haptics(&[*haptics]) {
            debug!("haptics not sent: {error}");
        }
    }

    /// `settings` and whether the frames follow the headset's gaze, for
    /// kestrel-server.
    fn stream_settings(&self, settings: &Settings) -> StreamSettings {
        StreamSettings {
            eye_tracked: self.gaze().follows_eyes,
            ..StreamSettings::from_settings(settings)
        }
    }

    /// Applies what the headset asked for, answers it and tells
    /// kestrel-server.
    fn answer_settings_request(&self, request: Settings) {
        match self.session.answer_settings_request(request) {
            Ok(applied) => {
                info!("the headset asked for {request:?}; now streaming with {applied:?}");
                report(
                    self.link.as_deref(),
                    &FromSession::Settings(self.stream_settings(&applied)),
                );
            }
            Err(error) => warn!("cannot answer the headset's settings request: {error}"),
        }
    }

    /// Streams at the headset's new display rate: the encoders and the
    /// transport take it from the session's settings, and the headset and
    /// kestrel-server are told.
    fn follow_display_rate(&self, refresh_millihertz: u32) {
        info!(
            "the headset's display refreshes at {} Hz; streaming at that rate",
            f64::from(refresh_millihertz) / 1000.0
        );
        let sent = self.session.send_settings(Settings {
            refresh_millihertz: Some(refresh_millihertz),
            ..Settings::default()
        });
        match sent {
            Ok(()) => report(
                self.link.as_deref(),
                &FromSession::Settings(self.stream_settings(&self.session.settings())),
            ),
            Err(error) => warn!("cannot change the stream's refresh rate: {error}"),
        }
    }

    /// Tells the headset to start or stop its microphone when
    /// kestrel-server has changed the setting.
    fn follow_microphone(&self, options: StreamOptions) {
        let wanted = wants_microphone(self.link.as_deref(), options);
        if self.microphone.load(Ordering::Relaxed) == wanted
            || !self
                .session
                .capabilities()
                .audio
                .contains(AudioSet::MICROPHONE)
        {
            return;
        }
        let sent = self.session.send_settings(Settings {
            microphone: Some(wanted),
            ..Settings::default()
        });
        match sent {
            Ok(()) => {
                info!(
                    "turned the headset's microphone {}",
                    if wanted { "on" } else { "off" }
                );
                self.microphone.store(wanted, Ordering::Relaxed);
            }
            Err(error) => warn!("cannot change the headset's microphone: {error}"),
        }
    }

    /// Tells the headset which apps it can start when kestrel-server's list
    /// or the number of running apps has changed.
    fn follow_apps(&self, running: u32) {
        let Some(list) = self.link.as_deref().and_then(SessionLink::app_list) else {
            return;
        };
        let mut sent = self
            .apps_sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if sent
            .as_ref()
            .is_some_and(|sent| sent.running == running && Arc::ptr_eq(&sent.list, &list))
        {
            return;
        }
        if let Err(error) = self.session.send_apps(headset_apps(&list, running)) {
            debug!("cannot tell the headset which apps it can start: {error}");
            return;
        }
        *sent = Some(SentApps { list, running });
    }

    /// Passes the headset's request to start the app `id` to
    /// kestrel-server, if its list has that app.
    fn start_app(&self, id: &str) {
        let listed = self.link.as_deref().and_then(SessionLink::app_list);
        if listed.is_some_and(|listed| listed.apps.iter().any(|app| app.id == id)) {
            info!("the headset asked to start {id}");
            report(
                self.link.as_deref(),
                &FromSession::StartApp { id: id.to_owned() },
            );
        } else {
            warn!("the headset asked to start {id:?}, which kestrel-server does not list");
        }
    }
}

/// The apps of kestrel-server's list as the headset gets them: at most
/// [`MAX_APPS`], with names cut to [`MAX_APP_TEXT`] bytes and apps with
/// longer ids left out, so that `Apps` fits a control frame.
fn headset_apps(listed: &AppList, running: u32) -> Apps {
    let text = |text: &str| {
        let mut end = text.len().min(MAX_APP_TEXT);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text[..end].to_owned()
    };
    Apps {
        running: u16::try_from(running).unwrap_or(u16::MAX),
        apps: listed
            .apps
            .iter()
            .filter(|app| app.id.len() <= MAX_APP_TEXT)
            .take(MAX_APPS)
            .map(|app| App {
                id: app.id.clone(),
                name: text(&app.name),
                source: if app.steam {
                    AppSource::Steam
                } else {
                    AppSource::Other
                },
                starting: app.starting,
            })
            .collect(),
        error: listed.error.as_deref().map(text),
    }
}

/// Whether the headset should stream its microphone: as kestrel-server
/// last said, or as the command line says.
fn wants_microphone(link: Option<&SessionLink>, options: StreamOptions) -> bool {
    link.and_then(SessionLink::microphone)
        .unwrap_or(options.microphone)
}

/// Whether apps get the hand joints: as kestrel-server last said, or as the
/// command line says.
fn wants_finger_tracking(link: Option<&SessionLink>, options: StreamOptions) -> bool {
    link.and_then(SessionLink::finger_tracking)
        .unwrap_or(options.finger_tracking)
}

/// The eye the VR View shows: as kestrel-server last said, or as the
/// command line says.
fn view_eye(link: Option<&SessionLink>, options: StreamOptions) -> ViewEye {
    link.and_then(SessionLink::view_eye)
        .unwrap_or(options.view_eye)
}

/// Monado's display and system name for a headset with `display`: its eye
/// size, lowered to what the encoder takes at its display rate and rounded
/// down to the picture multiple.
fn monado_display(display: &Display, options: StreamOptions) -> (StreamConfig, HeadsetIdentity) {
    let config = stream_config(display, |width, height, frame_rate| {
        options
            .encoder_limits
            .map_or(Some((width, height)), |limits| {
                let peak = options.rate_control.mode.peak(options.most_bitrate());
                limits.largest(width, height, frame_rate, peak)
            })
            .map(|size| round_down(size, options.picture_multiple()))
    });
    (config, headset_identity(display))
}

/// The alpha band below each picture of `picture` size, where apps were
/// offered alpha blending.
fn alpha_band(config: &StreamConfig, picture: (u32, u32)) -> Option<AlphaFormat> {
    config
        .alpha_blend
        .then(|| AlphaFormat {
            scale: AlphaBand::DEFAULT_SCALE,
            picture_height: u16::try_from(picture.1).unwrap_or(u16::MAX),
        })
        .filter(|alpha| alpha.band(picture.0).is_some())
}

/// The tallest picture no taller than `picture` whose height, alone and with
/// its alpha band, is a multiple of `multiple`'s height. The encoded picture
/// includes the band, and AV1 cannot crop it. `picture` stays as it is where
/// no height fits.
fn fit_alpha_band(picture: (u32, u32), multiple: (u32, u32)) -> (u32, u32) {
    let (width, tallest) = picture;
    let fits = |height: &u32| {
        AlphaBand::new(AlphaBand::DEFAULT_SCALE, width, *height)
            .is_some_and(|band| band.picture_height().is_multiple_of(multiple.1))
    };
    let height = (1..=tallest / multiple.1)
        .rev()
        .map(|multiples| multiples * multiple.1)
        .find(fits)
        .unwrap_or(tallest);
    (width, height)
}

/// Accepts headsets one after another until the process ends. Breaks if
/// the server fails, so that Monado stops.
fn serve_headsets(state: &Weak<StreamState>) -> ControlFlow<()> {
    loop {
        let (incoming, codec) = match next_headset(state) {
            Ok(Some(accepted)) => accepted,
            Ok(None) => return ControlFlow::Continue(()),
            Err(error) => {
                warn!("{error:#}; stopping the session");
                return ControlFlow::Break(());
            }
        };
        let Some(strong) = state.upgrade() else {
            return ControlFlow::Continue(());
        };
        let connected = strong.connect(incoming, codec);
        drop(strong);
        match connected {
            Ok(events) => handle_events(&events, state),
            Err(error) => warn!("{error:#}"),
        }
        let Some(strong) = state.upgrade() else {
            return ControlFlow::Continue(());
        };
        if strong.ending.load(Ordering::Relaxed) {
            return ControlFlow::Continue(());
        }
        strong.disconnected();
    }
}

/// Waits for a headset that decodes H.265 and returns it with the codec to
/// stream to it, as [`stream_codec`] chooses. Returns `None` once the
/// process ends. The server is locked only to check for a headset, so that
/// the link thread can take the lock to turn pairing on and off: a lock held
/// through each wait and taken again at once starves it.
fn next_headset(state: &Weak<StreamState>) -> Result<Option<(Incoming, Codec)>> {
    loop {
        let Some(state) = state.upgrade() else {
            return Ok(None);
        };
        if state.ending.load(Ordering::Relaxed) {
            return Ok(None);
        }
        state.report_slimevr();
        state.follow_finger_tracking();
        let accepted = state
            .server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .accept_timeout(Duration::ZERO);
        match accepted {
            Ok(None) => {
                drop(state);
                thread::sleep(ACCEPT_POLL);
            }
            Ok(Some(incoming)) => {
                let shared = incoming.capabilities().codecs;
                let codec = stream_codec(shared, incoming.hello().codec, state.options().ten_bit);
                if shared.contains(codec.flag()) {
                    return Ok(Some((incoming, codec)));
                }
                warn!(
                    "turned away {}: it cannot decode H.265",
                    incoming.peer_addr()
                );
                incoming.decline("this headset cannot decode H.265");
            }
            Err(error @ Error::VersionMismatch { .. }) => warn!("{error}"),
            Err(error) => return Err(error).context("cannot accept headsets"),
        }
    }
}

/// How the encoders run: the stream's options, the foveation share, the
/// encoded picture's size, the codec and the alpha band a headset that asks
/// for one gets.
#[derive(Debug, Clone, Copy)]
struct Encoding {
    options: StreamOptions,
    foveation: Thousandths,
    picture: (u32, u32),
    codec: Codec,
    alpha: Option<AlphaFormat>,
}

/// The stream's alpha band if the headset that sent `hello` shows the room
/// behind alpha-blended frames.
fn alpha_for(alpha: Option<AlphaFormat>, hello: &Hello) -> Option<AlphaFormat> {
    alpha.filter(|_| hello.blend.contains(BlendSet::ALPHA_BLEND))
}

/// The codec a stream starts with: the one the headset asks for where both
/// sides have it, else H.265 10-bit where both sides have it and the PC's
/// `ten_bit` is on, else H.265.
fn stream_codec(shared: CodecSet, asked: Option<Codec>, ten_bit: bool) -> Codec {
    match asked {
        Some(codec @ (Codec::H265 | Codec::H265TenBit | Codec::Av1 | Codec::Av1TenBit))
            if shared.contains(codec.flag()) =>
        {
            codec
        }
        _ if ten_bit && shared.contains(CodecSet::H265_10BIT) => Codec::H265TenBit,
        _ => Codec::H265,
    }
}

fn codec_name(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "H.264",
        Codec::H265 => "H.265",
        Codec::H265TenBit => "H.265 10-bit",
        Codec::Av1 => "AV1",
        Codec::Av1TenBit => "AV1 10-bit",
    }
}

/// `size` rounded down to multiples of `multiple`, at least one multiple.
fn round_down(size: (u32, u32), multiple: (u32, u32)) -> (u32, u32) {
    let round = |length: u32, step: u32| (length - length % step).max(step);
    (round(size.0, multiple.0), round(size.1, multiple.1))
}

/// Starts `incoming`'s session with `config` and `encoding`. The eye size is
/// Monado's, whatever the headset asked for.
fn start_streaming(
    incoming: Incoming,
    config: &StreamConfig,
    encoding: Encoding,
    microphone: bool,
    link: Option<&SessionLink>,
) -> Result<(ServerSession, Receiver<ServerEvent>)> {
    let Encoding {
        options,
        foveation,
        picture,
        codec,
        alpha,
    } = encoding;
    info!(
        "{} connected from {}; streaming {} {}x{} per eye at {} Hz",
        incoming
            .hello()
            .device_name
            .as_deref()
            .unwrap_or("a headset"),
        incoming.peer_addr(),
        codec_name(codec),
        config.eye_width,
        config.eye_height,
        f64::from(config.refresh_millihertz) / 1000.0
    );
    if foveation < Thousandths::ONE {
        info!("foveation encodes each eye as {}x{}", picture.0, picture.1);
    }
    if let Some(alpha) = alpha {
        info!(
            "apps can show the room; each picture carries its alpha at 1/{} resolution",
            alpha.scale
        );
    }
    let headset = Headset {
        name: incoming.hello().device_name.clone(),
        address: incoming.peer_addr(),
        public_key: incoming.client_key(),
    };
    let microphone = incoming
        .capabilities()
        .audio
        .contains(AudioSet::MICROPHONE)
        .then_some(microphone);
    let started = incoming
        .with_max_bitrate(options.most_bitrate())
        .accept(settings(
            config, options, foveation, codec, microphone, alpha,
        ))
        .context("cannot start the session")?;
    report(link, &FromSession::Streaming { headset });
    report(
        link,
        &FromSession::Settings(StreamSettings::from_settings(&started.0.settings())),
    );
    Ok(started)
}

fn report(link: Option<&SessionLink>, message: &FromSession) {
    if let Some(link) = link {
        link.report(message);
    }
}

/// The rate the headset's display refreshes at, as `hello` names it
/// (protocol.md section 4.9): the rate it displays at now, or else the only
/// rate it offers.
pub(crate) fn hello_refresh_millihertz(hello: &Hello) -> Option<u32> {
    let plausible = |millihertz: &u32| REFRESH_RANGE_MILLIHERTZ.contains(millihertz);
    let only_offered = match hello.refresh_rates_millihertz.as_slice() {
        [only] => Some(*only),
        _ => None,
    };
    hello
        .display_refresh_millihertz
        .filter(plausible)
        .or(only_offered.filter(plausible))
}

/// The eye size of a headset with `display`, rounded down to even sizes for
/// the encoder, at its display rate. `largest` gives the largest size the
/// encoder takes within a width and height at a frame rate, which the eye
/// size is lowered to.
fn stream_config(
    display: &Display,
    largest: impl FnOnce(u32, u32, u32) -> Option<(u32, u32)>,
) -> StreamConfig {
    let size = if display.eye_width == 0 || display.eye_height == 0 {
        DEFAULT_EYE_SIZE
    } else {
        ViewSize {
            width: display.eye_width,
            height: display.eye_height,
        }
    };
    let asked = (u32::from(size.width & !1), u32::from(size.height & !1));
    let refresh_millihertz = display
        .refresh_millihertz
        .unwrap_or(DEFAULT_REFRESH_MILLIHERTZ);
    let rate = frame_rate(refresh_millihertz);
    let (eye_width, eye_height) = largest(asked.0, asked.1, rate).unwrap_or(asked);
    if (eye_width, eye_height) != asked {
        warn!(
            "the encoder takes at most {eye_width}x{eye_height} per eye at {rate} Hz; streaming \
             that instead of the {}x{} the headset asked for",
            asked.0, asked.1
        );
    }
    StreamConfig {
        eye_width,
        eye_height,
        refresh_millihertz,
        alpha_blend: display.alpha_blend,
    }
}

/// The name and vendor id the headset's runtime reports, with the name cut
/// to what Monado holds.
fn headset_identity(display: &Display) -> HeadsetIdentity {
    let mut name = display.name.clone().unwrap_or_default();
    if name.len() > MAX_HEADSET_NAME_BYTES {
        let end = name.floor_char_boundary(MAX_HEADSET_NAME_BYTES);
        name.truncate(end);
    }
    HeadsetIdentity {
        name,
        vendor_id: display.vendor_id.unwrap_or_default(),
        has_vendor_id: display.vendor_id.is_some(),
    }
}

/// Each eye's field of view and the distance between the eyes of a headset
/// with `display`, which `Hello` carries from protocol 1.9. Values the runtime would reject in a
/// projection layer, and an IPD outside [`IPD_RANGE_MICROMETERS`], are left
/// out for Monado's defaults.
fn headset_views(display: &Display) -> HeadsetViews {
    let fovs = display.eye_fovs.filter(|fovs| {
        let valid = fovs.iter().all(fov_is_valid);
        if !valid {
            warn!("the headset named fields of view {fovs:?}; using the default 100°");
        }
        valid
    });
    let ipd_micrometers = display.ipd_micrometers.filter(|ipd| {
        let plausible = IPD_RANGE_MICROMETERS.contains(ipd);
        if !plausible {
            warn!("the headset named an IPD of {ipd} µm; using 63 mm");
        }
        plausible
    });
    #[expect(
        clippy::cast_precision_loss,
        reason = "IPDs in micrometers are far below f32's integer precision"
    )]
    let ipd_m = ipd_micrometers.map_or(DEFAULT_IPD_M, |ipd| ipd as f32 / 1_000_000.0);
    let bridge_fov = |fov: &EyeFov| ffi::Fov {
        angle_left: fov.angle_left,
        angle_right: fov.angle_right,
        angle_up: fov.angle_up,
        angle_down: fov.angle_down,
    };
    HeadsetViews {
        fovs: fovs.unwrap_or_default().each_ref().map(bridge_fov),
        has_fovs: fovs.is_some(),
        ipd_m,
    }
}

/// Whether OpenXR takes `fov` in a projection view: each edge less than a
/// right angle from the view direction, left of right and below up.
fn fov_is_valid(fov: &EyeFov) -> bool {
    let angles = [
        fov.angle_left,
        fov.angle_right,
        fov.angle_up,
        fov.angle_down,
    ];
    angles.iter().all(|angle| angle.abs() < FRAC_PI_2)
        && fov.angle_left < fov.angle_right
        && fov.angle_down < fov.angle_up
}

/// `codec` at the configured bitrate and mode with the foveation share, the
/// microphone if the headset streams it, and the alpha band if its pictures
/// carry one.
fn settings(
    config: &StreamConfig,
    options: StreamOptions,
    foveation: Thousandths,
    codec: Codec,
    microphone: Option<bool>,
    alpha: Option<AlphaFormat>,
) -> Settings {
    Settings {
        codec: Some(codec),
        view_size: Some(ViewSize {
            width: u16::try_from(config.eye_width).unwrap_or(u16::MAX),
            height: u16::try_from(config.eye_height).unwrap_or(u16::MAX),
        }),
        refresh_millihertz: Some(config.refresh_millihertz),
        bitrate_bps: Some(options.bitrate_at(frame_rate(config.refresh_millihertz))),
        bitrate_mode: Some(options.bitrate_mode),
        microphone,
        foveation: Some(foveation),
        fovea: Some(Thousandths(kestrel_foveation::DEFAULT_FOVEA)),
        fixed_gaze: Some(GazeOffset::default()),
        alpha,
        ..Default::default()
    }
}

/// Applies the connection's events until it ends, the process ends or
/// kestrel-server ends it.
fn handle_events(events: &Receiver<ServerEvent>, state: &Weak<StreamState>) {
    let mut flush_buffers = FlushBuffers::new(monotonic_ns());
    let mut next_telemetry_ns = state
        .upgrade()
        .and_then(|state| state.connection())
        .map_or(0, |connection| connection.telemetry().next_due_ns());
    loop {
        let received = events.recv_timeout(IDLE_POLL);
        let Some(state) = state.upgrade() else {
            return;
        };
        let Some(connection) = state.connection() else {
            return;
        };
        match received {
            Ok(ServerEvent::Closed(cause)) => {
                connection.link_up.store(false, Ordering::Relaxed);
                state.set_link_up(false);
                info!("the headset's connection ended ({cause:?})");
                return;
            }
            Ok(event) => handle_event(&event, &state, &connection),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        state.follow_finger_tracking();
        if state
            .link
            .as_deref()
            .is_some_and(SessionLink::take_disconnect)
        {
            info!("kestrel-server ended the headset's connection");
            connection.session.end("the connection was ended on the PC");
            return;
        }
        if let Some(reason) = connection.failure.get() {
            connection.session.end(reason);
            return;
        }
        connection.follow_microphone(state.options);
        connection.follow_apps(state.apps.load(Ordering::Relaxed));
        slimevr::expire_stale_poses();
        state.report_slimevr();
        let now_ns = monotonic_ns();
        if now_ns >= next_telemetry_ns {
            let due = {
                let mut telemetry = connection.telemetry();
                let due = telemetry.take_due(now_ns, &mut flush_buffers);
                next_telemetry_ns = telemetry.next_due_ns();
                due
            };
            if let Some(due) = due {
                let live = due.finish(
                    |bitrate| {
                        telemetry::log_rate(connection.session(), bitrate);
                        if connection.microphone.load(Ordering::Relaxed) {
                            telemetry::log_microphone();
                        }
                    },
                    || LinkState::of(connection.session()),
                );
                if let Some(live) = live {
                    report(state.link.as_deref(), &FromSession::Telemetry(live));
                }
            }
        }
    }
}

/// Takes a tracking record. `server_ns` places a headset time on the
/// server's clock, once the clocks are synchronized.
fn handle_input(
    record: &InputRecord,
    server_ns: impl Fn(i64) -> Option<i64>,
    connection: &Connection,
) {
    match record {
        InputRecord::HeadPose(head) => {
            if let Some(at_ns) = server_ns(head.time) {
                let added = HEAD_POSES
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(
                        at_ns,
                        &Motion::reported(head.pose, &head.velocity, head.flags),
                    );
                if added {
                    slimevr::feed(FedDevice::Head, head.pose, head.flags);
                }
            }
        }
        InputRecord::EyeGaze(gaze) => {
            if gaze.is_tracked()
                && let Some(at_ns) = server_ns(gaze.time)
            {
                connection.gaze().filter.push(at_ns, gaze.direction);
            }
        }
        InputRecord::ControllerPose(pose) => {
            if let Some(at_ns) = server_ns(pose.time)
                && controllers().push_pose(at_ns, pose)
            {
                slimevr::feed(slimevr::controller(pose.hand), pose.grip, pose.flags);
            }
        }
        InputRecord::ControllerInput(input) => {
            if let Some(at_ns) = server_ns(input.time)
                && controllers().push_input(at_ns, input)
            {
                debug!(
                    "{:?} controller: buttons {:?}, trigger {}, squeeze {}, thumbstick {:?}",
                    input.hand, input.buttons, input.trigger, input.squeeze, input.thumbstick
                );
            }
        }
        InputRecord::HandJoints(hand) => {
            if let Some(at_ns) = server_ns(hand.time) {
                controllers().push_joints(at_ns, hand);
            }
        }
        InputRecord::Haptics(_) => {}
    }
}

/// Applies one event other than `Closed`.
fn handle_event(event: &ServerEvent, state: &StreamState, connection: &Connection) {
    let clock = || connection.session.clock_offset();
    // Samples before the first clock sync cannot be placed in time.
    let server_ns = |xr_time| clock().map(|clock| clock.to_server_ns(xr_time).cast_signed());
    match event {
        ServerEvent::Input(record) => handle_input(record, server_ns, connection),
        ServerEvent::Feedback(FeedbackRecord::FrameTimes(times)) => {
            if let (Some(eye), Some(clock)) = (Eye::from_stream(times.stream), clock()) {
                let client = client_times(times, clock);
                let sent = {
                    let mut telemetry = connection.telemetry();
                    let sent = telemetry.sent_frame(eye, times.frame_index);
                    telemetry.record_client(eye, times.frame_index, client);
                    sent
                };
                if let (Some(sent), Some(decoded_ns)) = (sent, client.decode_end_ns) {
                    frame_pacer().record_decoded(eye, sent, decoded_ns.cast_signed());
                }
            }
        }
        ServerEvent::Feedback(FeedbackRecord::DisplayTiming(timing)) => {
            if let Some(clock) = clock() {
                let server_ns = |xr_time| clock.to_server_ns(xr_time).cast_signed();
                let changed = frame_pacer().set_headset_timing(
                    HeadsetTiming {
                        display_ns: server_ns(timing.predicted_display_time),
                        period_ns: timing.predicted_display_period_ns,
                        latch_ns: server_ns(timing.latch_time),
                    },
                    monotonic_ns().cast_signed(),
                );
                if let Some(refresh_millihertz) = changed {
                    connection.follow_display_rate(refresh_millihertz);
                }
            }
        }
        ServerEvent::Feedback(
            FeedbackRecord::AudioPlayback(_) | FeedbackRecord::AudioCapture(_),
        )
        | ServerEvent::Microphone(_) => handle_audio_event(event, connection),
        ServerEvent::RecoveryRequested {
            eye,
            frame_index,
            reference,
        } => {
            info!("{eye:?} eye asked to recover at frame {frame_index:?} from {reference:?}");
            connection.telemetry().record_recovery_request();
            connection.wanted[*eye as usize]
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_request(recovery::Request {
                    frame_index: *frame_index,
                    reference: *reference,
                });
        }
        ServerEvent::LinkLost => {
            info!("link lost; pausing encoding until the headset resumes");
            connection.link_up.store(false, Ordering::Relaxed);
            state.set_link_up(false);
            slimevr::feed_untracked();
            report(connection.link.as_deref(), &FromSession::LinkLost);
        }
        ServerEvent::Resumed => {
            info!("headset resumed");
            for wanted in &connection.wanted {
                let mut wanted = wanted.lock().unwrap_or_else(PoisonError::into_inner);
                wanted.keyframe = true;
                wanted.requests.clear();
            }
            connection.link_up.store(true, Ordering::Relaxed);
            state.set_link_up(true);
            report(connection.link.as_deref(), &FromSession::LinkUp);
        }
        ServerEvent::SettingsRequested(request) => connection.answer_settings_request(*request),
        ServerEvent::StartAppRequested(id) => connection.start_app(id),
        ServerEvent::Feedback(_) | ServerEvent::Closed(_) => {}
    }
}

/// Applies an event of the audio output or the microphone stream.
fn handle_audio_event(event: &ServerEvent, connection: &Connection) {
    // Samples before the first clock sync cannot be placed in time.
    let server_ns = |xr_time| {
        connection
            .session
            .clock_offset()
            .map(|clock| clock.to_server_ns(xr_time))
    };
    match event {
        ServerEvent::Feedback(FeedbackRecord::AudioPlayback(playback)) => {
            if let (Some(played_ns), Some(captured_ns)) = (
                server_ns(playback.played),
                audio::captured_ns(playback.timestamp),
            ) {
                let latency_ns = played_ns.saturating_sub(captured_ns);
                connection.telemetry().record_audio_latency(latency_ns);
            }
        }
        ServerEvent::Feedback(FeedbackRecord::AudioCapture(capture)) => {
            if let Some(captured_ns) = server_ns(capture.captured) {
                microphone::captured(capture.timestamp, captured_ns);
            }
        }
        ServerEvent::Microphone(packet) => {
            let latency_ns = microphone::receive(packet);
            let mut telemetry = connection.telemetry();
            telemetry.record_microphone_packet();
            if let Some(latency_ns) = latency_ns {
                telemetry.record_microphone_latency(latency_ns);
            }
        }
        _ => {}
    }
}

fn client_times(times: &FrameTimes, clock: ClockOffset) -> ClientTimes {
    let server_ns = |stage: Option<NonZeroI64>| stage.map(|time| clock.to_server_ns(time.get()));
    ClientTimes {
        received_ns: server_ns(times.reassembled),
        decode_start_ns: server_ns(times.decode_start),
        decode_end_ns: server_ns(times.decode_end),
        composited_ns: server_ns(times.composited),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    use kestrel_netsim::{TcpProxy, UdpProxy};
    use kestrel_proto::control::{CloseReason, ProtocolVersion, Thousandths};
    use kestrel_proto::feedback::DisplayTiming;
    use kestrel_proto::frame::{FrameFlags, FrameMetadata};
    use kestrel_proto::input::{
        Buttons, ControllerInput, ControllerPose, HAND_JOINT_COUNT, HandJoint, HandJointFlags,
        HandJoints,
    };
    use kestrel_proto::{Fov, Hand, Pose, PoseFlags, Velocity};
    use kestrel_session_link::{SlimeVrState, StreamDefaults, ToSession};
    use kestrel_transport::{
        Client, ClientConfig, ClientEvent, ClientKeys, ClientReceivers, CloseCause, XrClock,
    };
    use tempfile::TempDir;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(15);

    fn loopback() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
    }

    /// A PC and a headset that paired, with their stores in temporary
    /// directories.
    struct Keys {
        server: ServerKeys,
        client: ClientKeys,
        _dirs: [TempDir; 2],
    }

    fn paired_keys() -> Keys {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let server = ServerKeys::open(dirs[0].path()).unwrap();
        let client = ClientKeys::open(dirs[1].path()).unwrap();
        server.add_headset(client.public_key(), None).unwrap();
        Keys {
            server,
            client,
            _dirs: dirs,
        }
    }

    fn client_config(server: SocketAddr, keys: &Keys) -> ClientConfig {
        keys.client
            .add_server(&server.to_string(), None, keys.server.public_key())
            .unwrap();
        let mut config = ClientConfig::new(
            server,
            hello(0, 0).capabilities,
            ViewSize {
                width: 1832,
                height: 1920,
            },
            vec![90_000],
            keys.client.clone(),
        );
        config.udp_bind = loopback();
        config
    }

    fn unlinked(server: Server) -> Listening {
        Listening {
            server: Arc::new(Mutex::new(server)),
            link: None,
        }
    }

    /// A stream on `listening` whose Monado display is the default one.
    fn start(listening: Listening, options: StreamOptions) -> Stream {
        Stream::start(listening, options, &Display::default(), None, || {}).expect("stream starts")
    }

    /// The headset's connection, once one streams.
    fn connected(stream: &Stream) -> Arc<Connection> {
        wait_until("a headset", || stream.is_link_up());
        stream.connection().expect("a headset streams")
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_connected(receivers: &ClientReceivers) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receivers.events.recv_timeout(left) {
                Ok(ClientEvent::Connected { resumed, .. }) => return resumed,
                Ok(_) => {}
                Err(error) => panic!("no session: {error}"),
            }
        }
    }

    static REPLACED_STOPPED: AtomicBool = AtomicBool::new(false);

    #[test]
    fn the_headset_gets_cut_names_no_long_ids_and_a_list_that_fits_a_frame() {
        let app = |id: String, name: String| kestrel_session_link::App {
            id,
            name,
            steam: true,
            starting: true,
        };
        let listed = AppList {
            apps: vec![
                app("steam:1".into(), "\u{e9}".repeat(100)),
                app("x".repeat(MAX_APP_TEXT + 1), "Long id".into()),
            ],
            error: Some("e".repeat(500)),
        };
        let apps = headset_apps(&listed, 70_000);
        assert_eq!(apps.running, u16::MAX);
        assert_eq!(apps.apps.len(), 1);
        assert_eq!(apps.apps[0].name, "\u{e9}".repeat(MAX_APP_TEXT / 2));
        assert_eq!(apps.apps[0].source, AppSource::Steam);
        assert_eq!(apps.error.map(|error| error.len()), Some(MAX_APP_TEXT));

        let largest = AppList {
            apps: (0..=MAX_APPS)
                .map(|_| app("i".repeat(MAX_APP_TEXT), "n".repeat(MAX_APP_TEXT)))
                .collect(),
            error: Some("e".repeat(MAX_APP_TEXT)),
        };
        let apps = headset_apps(&largest, 0);
        assert_eq!(apps.apps.len(), MAX_APPS);
        let mut inner = Vec::new();
        kestrel_proto::control::ControlMessage::Apps(apps)
            .encode_inner(&mut inner)
            .expect("the apps fit a sealed control frame");
    }

    #[test]
    fn pending_requests_keep_the_newest() {
        let mut wanted = Wanted::default();
        for frame_index in 0..100 {
            wanted.push_request(recovery::Request {
                frame_index: Some(frame_index),
                reference: Some(0),
            });
        }
        assert_eq!(wanted.requests.len(), MAX_PENDING_REQUESTS);
        assert_eq!(wanted.requests[0].frame_index, Some(36));
        assert_eq!(wanted.requests[63].frame_index, Some(99));
    }

    /// A stream on a PC that streams `pc_codecs`, whose first headset
    /// decodes `first_codecs` and loses its link, and the headset that
    /// takes over, which decodes `second_codecs`. The relays and the first
    /// client are kept alive with it.
    struct TakenOver {
        stream: Stream,
        first: Arc<Connection>,
        second: ClientReceivers,
        _held: (UdpProxy, TcpProxy, Client, ClientReceivers, Client),
    }

    fn take_over(
        pc_codecs: CodecSet,
        first_codecs: CodecSet,
        second_codecs: CodecSet,
    ) -> TakenOver {
        // The first headset goes through relays, so that it can go silent
        // like a killed client process.
        let udp = UdpProxy::new(1).expect("UDP relay binds");
        let keys = paired_keys();
        let mut config = server_config(loopback(), keys.server.clone());
        config.capabilities.codecs = pc_codecs;
        config.advertised_udp_port = Some(udp.client_side().port());
        let server = Server::bind(config).expect("server binds");
        udp.set_server(server.udp_addr());
        let tcp = TcpProxy::new(server.local_addr()).expect("TCP relay binds");
        let direct = server.local_addr();

        let mut first_config = client_config(tcp.addr(), &keys);
        first_config.capabilities.codecs = first_codecs;
        first_config.advertised_udp_port = Some(udp.server_side().port());
        let (first, first_receivers) = Client::connect(first_config).expect("client starts");
        udp.set_client(first.local_udp_addr());
        let stream = Stream::start(
            unlinked(server),
            StreamOptions {
                ten_bit: true,
                ..StreamOptions::default()
            },
            &Display::default(),
            None,
            || {
                REPLACED_STOPPED.store(true, Ordering::Relaxed);
            },
        )
        .expect("stream starts");
        let first_connection = connected(&stream);

        tcp.set_stalled(true);
        udp.set_blackhole(true);
        wait_until("link loss", || !stream.is_link_up());

        let mut second_config = client_config(direct, &keys);
        second_config.capabilities.codecs = second_codecs;
        let (second, second_receivers) = Client::connect(second_config).expect("client starts");
        udp.set_client(second.local_udp_addr());
        udp.set_blackhole(false);
        assert!(!wait_for_connected(&second_receivers));
        wait_until("the new connection", || {
            stream.is_link_up()
                && stream
                    .connection()
                    .is_some_and(|connection| !Arc::ptr_eq(&connection, &first_connection))
        });
        TakenOver {
            stream,
            first: first_connection,
            second: second_receivers,
            _held: (udp, tcp, first, first_receivers, second),
        }
    }

    #[test]
    fn new_headset_takes_over_without_stopping_monado() {
        let taken = take_over(CodecSet::H265, CodecSet::H265, CodecSet::H265);
        let metadata = FrameMetadata {
            display_time: 0,
            view_pose: Pose::default(),
            fov: Fov::default(),
            flags: FrameFlags::KEYFRAME,
            reference: None,
            foveation: None,
        };
        let index = connected(&taken.stream)
            .session()
            .send_frame(Eye::Left, &metadata, &[7; 3000])
            .expect("frame sent");
        assert_eq!(index, 0);
        let frame = taken
            .second
            .left
            .recv_timeout(TIMEOUT)
            .expect("frame arrives");
        assert_eq!(frame.frame_index, 0);
        assert!(!REPLACED_STOPPED.load(Ordering::Relaxed));
    }

    #[test]
    fn av1_streams_only_to_a_headset_that_asks_for_it() {
        let all = CodecSet::H265 | CodecSet::H265_10BIT | CodecSet::AV1 | CodecSet::AV1_10BIT;
        for codec in [Codec::Av1, Codec::Av1TenBit] {
            assert_eq!(stream_codec(all, Some(codec), true), codec);
            // A PC without the codec streams its own choice.
            assert_eq!(
                stream_codec(all - codec.flag(), Some(codec), true),
                Codec::H265TenBit
            );
        }
        assert_eq!(stream_codec(all, None, true), Codec::H265TenBit);
    }

    #[test]
    fn sizes_round_down_to_the_picture_multiple() {
        assert_eq!(round_down((2164, 2164), (8, 2)), (2160, 2164));
        assert_eq!(round_down((2160, 2160), (8, 2)), (2160, 2160));
        assert_eq!(round_down((2164, 2164), (2, 2)), (2164, 2164));
        assert_eq!(round_down((4, 2), (8, 2)), (8, 2));
    }

    #[test]
    fn pictures_with_an_alpha_band_keep_the_picture_multiple() {
        // 1632 rows with their band are 2056, which is not a multiple of 16.
        assert_eq!(fit_alpha_band((1536, 1632), (64, 16)), (1536, 1600));
        let band = AlphaBand::new(AlphaBand::DEFAULT_SCALE, 1536, 1600).expect("scale 2 is valid");
        assert_eq!(band.picture_height(), 2016);
        assert_eq!(fit_alpha_band((1536, 1600), (64, 16)), (1536, 1600));
        assert_eq!(fit_alpha_band((2704, 2704), (8, 2)), (2704, 2704));
        assert_eq!(fit_alpha_band((64, 48), (64, 16)), (64, 48));
    }

    #[test]
    fn a_headset_in_another_bit_depth_takes_over_in_its_own() {
        let both = CodecSet::H265 | CodecSet::H265_10BIT;
        for (first, second, depths) in [
            (both, CodecSet::H265, [BitDepth::Ten, BitDepth::Eight]),
            (CodecSet::H265, both, [BitDepth::Eight, BitDepth::Ten]),
        ] {
            let taken = take_over(both, first, second);
            let depth = |connection: &Connection| connection.encoder_config().bit_depth;
            assert_eq!(depth(&taken.first), depths[0]);
            assert_eq!(depth(&connected(&taken.stream)), depths[1]);
            assert!(!REPLACED_STOPPED.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn without_flags_the_encoder_runs_cbr_with_a_2_frame_buffer() {
        let args = Args::try_parse_from(["kestrel-session"]).expect("arguments parse");
        let rate_control = RateControl {
            mode: RateControlMode::Cbr,
            buffer_frames: 2,
        };
        assert_eq!(args.rate_control(), rate_control);
        assert_eq!(args.quality_level, None);
        assert_eq!(StreamOptions::default().rate_control, rate_control);
    }

    #[test]
    fn the_default_quality_level_is_1_where_it_fits_half_a_frame() {
        let options = StreamOptions::default();
        assert_eq!(options.quality_level(1832, 1920, 120), 1);
        assert_eq!(options.quality_level(2160, 2160, 90), 1);
        assert_eq!(options.quality_level(2160, 2160, 120), 0);
        assert_eq!(options.quality_level(2160, 2160, 72), 1);
        assert_eq!(options.quality_level(2704, 2704, 72), 0);
        assert_eq!(options.quality_level(2704, 2704, 90), 0);
        assert_eq!(options.quality_level(2704, 2704, 120), 0);
        // Level 1 fits up to 4.25 million pixels per eye at 120 Hz.
        assert_eq!(options.quality_level(2056, 2056, 120), 1);
        assert_eq!(options.quality_level(2064, 2064, 120), 0);
    }

    #[test]
    fn the_quality_level_flag_overrides_the_default() {
        let chosen = StreamOptions {
            quality_level: Some(3),
            ..StreamOptions::default()
        };
        assert_eq!(chosen.quality_level(2704, 2704, 120), 3);
        assert_eq!(chosen.quality_level(1832, 1920, 90), 3);
    }

    #[test]
    fn rate_control_flags_set_vbr_and_its_buffer() {
        let args = Args::try_parse_from([
            "kestrel-session",
            "--rate-control",
            "vbr",
            "--vbr-peak",
            "1.5",
            "--rate-buffer",
            "2",
            "--quality-level",
            "3",
        ])
        .expect("arguments parse");
        assert_eq!(
            args.rate_control(),
            RateControl {
                mode: RateControlMode::Vbr { peak_percent: 150 },
                buffer_frames: 2,
            }
        );
        assert_eq!(args.quality_level, Some(3));
        for wrong in [
            ["--vbr-peak", "0.9"],
            ["--vbr-peak", "11"],
            ["--rate-buffer", "0"],
        ] {
            assert!(
                Args::try_parse_from(["kestrel-session", wrong[0], wrong[1]]).is_err(),
                "{wrong:?}"
            );
        }
    }

    #[test]
    fn headsets_send_to_the_advertised_udp_port() {
        let udp = UdpProxy::new(2).expect("UDP relay binds");
        let relay_port = udp.client_side().port().to_string();
        let args = Args::try_parse_from([
            "kestrel-session",
            "--listen",
            "127.0.0.1:0",
            "--advertise-udp-port",
            &relay_port,
        ])
        .expect("arguments parse");
        let keys = paired_keys();
        let listening = bind_with(
            &args,
            keys.server.clone(),
            AudioSet::empty(),
            CodecSet::H265,
            None,
        )
        .expect("server binds");
        let (udp_addr, tcp_addr) = {
            let server = listening.server.lock().unwrap();
            (server.udp_addr(), server.local_addr())
        };
        udp.set_server(udp_addr);
        let (client, _receivers) =
            Client::connect(client_config(tcp_addr, &keys)).expect("client starts");
        udp.set_client(client.local_udp_addr());
        let stream = start(listening, StreamOptions::default());
        // Clock sync answers are the client's first datagrams.
        let connection = connected(&stream);
        wait_until("a clock sync through the relay", || {
            connection.session().clock_offset().is_some()
        });
        assert!(udp.upstream_stats().forwarded > 0);
    }

    #[test]
    fn the_runtime_starts_before_a_headset_connects() {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let address = server.local_addr();
        let started = Instant::now();
        let stream = start(unlinked(server), StreamOptions::default());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            stream.config(),
            StreamConfig {
                eye_width: 1832,
                eye_height: 1920,
                refresh_millihertz: 90_000,
                alpha_blend: false,
            }
        );
        assert!(stream.connection().is_none());
        assert!(!stream.is_link_up());
        thread::sleep(Duration::from_millis(600));
        let (_client, receivers) =
            Client::connect(client_config(address, &keys)).expect("client starts");
        wait_for_connected(&receivers);
        connected(&stream);
    }

    #[test]
    fn the_session_reports_its_headset_to_kestrel_server() {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let (client, receivers) =
            Client::connect(client_config(server.local_addr(), &keys)).expect("client starts");
        let (daemon, session_end) = UnixStream::pair().expect("socket pair");
        let listening = Listening {
            server: Arc::new(Mutex::new(server)),
            link: Some(SessionLink::new(session_end)),
        };
        let _stream = start(listening, StreamOptions::default());
        wait_for_connected(&receivers);
        let mut lines = BufReader::new(daemon).lines();
        let mut next = || -> FromSession {
            kestrel_session_link::decode(&lines.next().expect("a line").expect("readable"))
                .expect("a message")
        };
        assert_eq!(next(), FromSession::Waiting);
        assert_eq!(
            next(),
            FromSession::SlimeVr {
                state: SlimeVrState::Off,
                trackers: 0
            }
        );
        let FromSession::Streaming { headset } = next() else {
            panic!("expected the streaming report");
        };
        assert_eq!(headset.public_key, keys.client.public_key());
        assert_eq!(headset.address.ip(), client.local_udp_addr().ip());
        let FromSession::Settings(settings) = next() else {
            panic!("expected the stream's settings");
        };
        assert_eq!(
            settings,
            StreamSettings {
                codec: "h265".into(),
                eye_width: 1832,
                eye_height: 1920,
                refresh_millihertz: 90_000,
                bitrate_bps: 60_000_000,
                adaptive: true,
                min_bitrate_bps: 10_000_000,
                pacing: 0.25,
                min_parity: 0.1,
                max_parity: 0.1,
                foveation: 1.0,
                fovea: 0.15,
                eye_tracked: false,
            }
        );
        let FromSession::Telemetry(telemetry) = next() else {
            panic!("expected statistics within a second or so");
        };
        assert!(telemetry.frame_rate.abs() < f64::EPSILON, "{telemetry:?}");
        assert_eq!(telemetry.keyframes, 0);
    }

    #[test]
    fn the_headset_changes_bitrate_pacing_and_parity_mid_stream() {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let (client, receivers) =
            Client::connect(client_config(server.local_addr(), &keys)).expect("client starts");
        let (daemon, session_end) = UnixStream::pair().expect("socket pair");
        let listening = Listening {
            server: Arc::new(Mutex::new(server)),
            link: Some(SessionLink::new(session_end)),
        };
        let stream = start(listening, StreamOptions::default());
        wait_for_connected(&receivers);
        let connection = connected(&stream);
        assert_eq!(connection.session().video_bitrate(), 60_000_000);

        let request = Settings {
            bitrate_bps: Some(30_000_000),
            bitrate_mode: Some(BitrateMode::Fixed),
            min_bitrate_bps: Some(20_000_000),
            pacing: Some(Thousandths(500)),
            min_parity: Some(Thousandths(200)),
            max_parity: Some(Thousandths(400)),
            ..Settings::default()
        };
        client.request_settings(request).expect("request sent");
        let deadline = Instant::now() + TIMEOUT;
        let answer = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receivers.events.recv_timeout(left) {
                Ok(ClientEvent::Settings(settings)) => break settings,
                Ok(_) => {}
                Err(error) => panic!("no answer: {error}"),
            }
        };
        assert_eq!(answer, connection.session().settings());
        assert_eq!(
            answer,
            settings(
                &connection.config,
                StreamOptions::default(),
                FOVEATION,
                Codec::H265,
                None,
                None
            )
            .merged(request)
        );
        assert_eq!(connection.session().video_bitrate(), 30_000_000);
        let parity = connection.session().parity_ratio();
        assert!((0.2..0.25).contains(&parity), "{parity}");

        let reports = BufReader::new(daemon).lines().map(|line| {
            kestrel_session_link::decode::<FromSession>(&line.expect("readable"))
                .expect("a message")
        });
        let reported = reports
            .filter_map(|message| match message {
                FromSession::Settings(settings) => Some(settings),
                _ => None,
            })
            .nth(1)
            .expect("the changed settings");
        assert_eq!(
            (
                reported.bitrate_bps,
                reported.adaptive,
                reported.min_bitrate_bps
            ),
            (30_000_000, false, 20_000_000)
        );
        assert!((reported.pacing - 0.5).abs() < 1e-9);
        assert!((reported.min_parity - 0.2).abs() < 1e-9);
        assert!((reported.max_parity - 0.4).abs() < 1e-9);
    }

    /// Starts a stream with `options` and returns the connection and a
    /// function that asks for a bitrate and returns the one in effect.
    fn bitrate_asker(options: StreamOptions) -> (Arc<Connection>, impl Fn(u64) -> Option<u64>) {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let (client, receivers) =
            Client::connect(client_config(server.local_addr(), &keys)).expect("client starts");
        let stream = start(unlinked(server), options);
        wait_for_connected(&receivers);
        let connection = connected(&stream);
        let ask = move |bitrate_bps| {
            // The stream ends with the server, which must outlive the asking.
            let _stream = &stream;
            client
                .request_settings(Settings {
                    bitrate_bps: Some(bitrate_bps),
                    ..Settings::default()
                })
                .expect("request sent");
            let deadline = Instant::now() + TIMEOUT;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match receivers.events.recv_timeout(left) {
                    Ok(ClientEvent::Settings(settings)) => break settings.bitrate_bps,
                    Ok(_) => {}
                    Err(error) => panic!("no answer: {error}"),
                }
            }
        };
        (connection, ask)
    }

    #[test]
    fn the_headset_asks_for_a_bitrate_up_to_the_sessions() {
        let (connection, ask) = bitrate_asker(StreamOptions {
            bitrate_bps: Some(40_000_000),
            ..StreamOptions::default()
        });
        assert_eq!(ask(90_000_000), Some(40_000_000));
        assert_eq!(ask(30_000_000), Some(30_000_000));
        assert_eq!(connection.encoder_config().bitrate, 40_000_000);
    }

    #[test]
    fn without_a_bitrate_the_headset_asks_for_more_than_the_default() {
        let (connection, ask) = bitrate_asker(StreamOptions::default());
        let default = connection.session().settings().bitrate_bps;
        assert_eq!(default, Some(60_000_000));
        assert_eq!(ask(150_000_000), Some(150_000_000));
        assert_eq!(ask(u64::MAX), default);
        assert_eq!(connection.encoder_config().bitrate, MOST_ASKED_BITRATE_BPS);
    }

    #[test]
    fn the_view_eye_is_left_unless_chosen() {
        let args = Args::try_parse_from(["kestrel-session"]).expect("arguments parse");
        assert_eq!(args.view_eye, ViewEyeArg::Left);
        assert_eq!(StreamOptions::default().view_eye, ViewEye::Left);
        let args = Args::try_parse_from(["kestrel-session", "--view-eye", "right"])
            .expect("arguments parse");
        assert_eq!(args.view_eye, ViewEyeArg::Right);
        assert!(Args::try_parse_from(["kestrel-session", "--view-eye", "both"]).is_err());
    }

    #[test]
    fn kestrel_server_chooses_the_view_eye() {
        let (mut daemon, session_end) = UnixStream::pair().expect("socket pair");
        let mut send = |message| {
            daemon
                .write_all(&kestrel_session_link::encode(&message))
                .expect("the session reads the link");
        };
        send(ToSession::Pairing { on: false });
        let link = SessionLink::new(session_end);
        let server = Arc::new(Mutex::new(
            Server::bind(server_config(loopback(), paired_keys().server)).expect("server binds"),
        ));
        link.serve_pairing(server).expect("the link thread starts");
        let options = StreamOptions {
            view_eye: ViewEye::Right,
            ..StreamOptions::default()
        };
        assert_eq!(view_eye(Some(&link), options), ViewEye::Right);
        assert_eq!(view_eye(None, options), ViewEye::Right);
        send(ToSession::ViewEye { eye: ViewEye::Left });
        wait_until("the daemon's eye to apply", || {
            view_eye(Some(&link), options) == ViewEye::Left
        });
    }

    #[test]
    fn kestrel_server_turns_finger_tracking_on_and_off() {
        let args = Args::try_parse_from(["kestrel-session"]).expect("arguments parse");
        assert!(!args.finger_tracking);
        let args = Args::try_parse_from(["kestrel-session", "--finger-tracking"])
            .expect("arguments parse");
        assert!(args.finger_tracking);

        let (mut daemon, session_end) = UnixStream::pair().expect("socket pair");
        let mut send = |message| {
            daemon
                .write_all(&kestrel_session_link::encode(&message))
                .expect("the session reads the link");
        };
        send(ToSession::Pairing { on: false });
        let link = SessionLink::new(session_end);
        let server = Arc::new(Mutex::new(
            Server::bind(server_config(loopback(), paired_keys().server)).expect("server binds"),
        ));
        link.serve_pairing(server).expect("the link thread starts");
        let options = StreamOptions {
            finger_tracking: true,
            ..StreamOptions::default()
        };
        assert!(wants_finger_tracking(Some(&link), options));
        assert!(!wants_finger_tracking(None, StreamOptions::default()));
        send(ToSession::FingerTracking { on: false });
        wait_until("the daemon's setting to apply", || {
            !wants_finger_tracking(Some(&link), options)
        });
    }

    #[test]
    fn kestrel_server_turns_the_headsets_microphone_on_and_off() {
        let keys = paired_keys();
        let mut config = server_config(loopback(), keys.server.clone());
        config.capabilities.audio = AudioSet::MICROPHONE;
        let server = Arc::new(Mutex::new(Server::bind(config).expect("server binds")));
        let address = server.lock().unwrap().local_addr();
        let mut config = client_config(address, &keys);
        config.capabilities.audio = AudioSet::MICROPHONE;
        let (client, receivers) = Client::connect(config).expect("client starts");
        let (mut daemon, session_end) = UnixStream::pair().expect("socket pair");
        let mut send = |message| {
            daemon
                .write_all(&kestrel_session_link::encode(&message))
                .expect("the session reads the link");
        };
        send(ToSession::Pairing { on: false });
        let link = SessionLink::new(session_end);
        link.serve_pairing(Arc::clone(&server))
            .expect("the link thread starts");
        let options = StreamOptions {
            microphone: true,
            ..StreamOptions::default()
        };
        let listening = Listening {
            server,
            link: Some(link),
        };
        let _stream = start(listening, options);
        wait_for_connected(&receivers);
        assert!(client.microphone_on());
        send(ToSession::Microphone { on: false });
        wait_until("the microphone to turn off", || !client.microphone_on());
        send(ToSession::Microphone { on: true });
        wait_until("the microphone to turn on", || client.microphone_on());
    }

    static CLOSED_STOPPED: AtomicBool = AtomicBool::new(false);

    /// A linked stream with a paired headset that has not connected yet,
    /// and the daemon's end of the link.
    struct Linked {
        stream: Stream,
        keys: Keys,
        address: SocketAddr,
        daemon: UnixStream,
        reports: std::io::Lines<BufReader<UnixStream>>,
    }

    impl Linked {
        fn new(display_file: Option<DisplayFile>) -> Self {
            let keys = paired_keys();
            let server = Arc::new(Mutex::new(
                Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds"),
            ));
            let address = server.lock().unwrap().local_addr();
            let (mut daemon, session_end) = UnixStream::pair().expect("socket pair");
            daemon
                .write_all(&kestrel_session_link::encode(&ToSession::Pairing {
                    on: false,
                }))
                .expect("the session reads the link");
            let link = SessionLink::new(session_end);
            link.serve_pairing(Arc::clone(&server))
                .expect("the link thread starts");
            let stream = Stream::start(
                Listening {
                    server,
                    link: Some(link),
                },
                StreamOptions::default(),
                &Display::default(),
                display_file,
                || {
                    CLOSED_STOPPED.store(true, Ordering::Relaxed);
                },
            )
            .expect("stream starts");
            let reports = BufReader::new(daemon.try_clone().expect("socket clones")).lines();
            Self {
                stream,
                keys,
                address,
                daemon,
                reports,
            }
        }

        fn send(&mut self, message: &ToSession) {
            self.daemon
                .write_all(&kestrel_session_link::encode(message))
                .expect("the session reads the link");
        }

        /// The next report other than statistics, pairing and SlimeVR.
        fn next(&mut self) -> FromSession {
            loop {
                let line = self.reports.next().expect("a line").expect("readable");
                let message = kestrel_session_link::decode(&line).expect("a message");
                if !matches!(
                    message,
                    FromSession::Telemetry(_)
                        | FromSession::Pairing { .. }
                        | FromSession::SlimeVr { .. }
                ) {
                    return message;
                }
            }
        }

        fn connect(&mut self, config: ClientConfig) -> (Client, ClientReceivers) {
            let (client, receivers) = Client::connect(config).expect("client starts");
            wait_for_connected(&receivers);
            assert!(matches!(self.next(), FromSession::Streaming { .. }));
            assert!(matches!(self.next(), FromSession::Settings(_)));
            (client, receivers)
        }
    }

    #[test]
    fn headsets_connect_and_disconnect_while_monado_runs() {
        let mut linked = Linked::new(None);
        assert_eq!(linked.next(), FromSession::Waiting);
        let config = client_config(linked.address, &linked.keys);
        let (client, _receivers) = linked.connect(config.clone());
        let first = connected(&linked.stream);
        client.close();
        assert_eq!(linked.next(), FromSession::Waiting);
        assert!(linked.stream.connection().is_none());

        // The next headset asks for 120 Hz and gets new encoder settings at
        // Monado's eye size.
        let mut faster = config.clone();
        faster.display_refresh_millihertz = Some(120_000);
        let (_client, receivers) = linked.connect(faster);
        let second = connected(&linked.stream);
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(first.encoder_config().frame_rate, 90);
        assert_eq!(second.encoder_config().frame_rate, 120);
        assert_eq!(
            (second.config.eye_width, second.config.eye_height),
            (1832, 1920)
        );

        // kestrel-server ends it, and the headset learns at once, even while
        // an encoder thread still holds the connection.
        linked.send(&ToSession::Disconnect);
        assert_eq!(
            ended(&receivers).as_deref(),
            Some("the connection was ended on the PC")
        );
        drop(second);
        assert_eq!(linked.next(), FromSession::Waiting);
        assert!(linked.stream.connection().is_none());
        assert!(!CLOSED_STOPPED.load(Ordering::Relaxed));
        linked.connect(config);
    }

    /// The PC's reason for ending the headset's session for good.
    fn ended(receivers: &ClientReceivers) -> Option<String> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receivers.events.recv_timeout(left) {
                Ok(ClientEvent::Closed(CloseCause::Peer { reason, detail })) => {
                    assert_eq!(reason, CloseReason::NORMAL);
                    return detail;
                }
                Ok(ClientEvent::Closed(cause)) => panic!("ended by {cause:?}"),
                Ok(_) => {}
                Err(error) => panic!("the headset was not told: {error}"),
            }
        }
    }

    #[test]
    fn a_headset_whose_eye_cannot_be_encoded_is_told_why() {
        let mut linked = Linked::new(None);
        assert_eq!(linked.next(), FromSession::Waiting);
        let config = client_config(linked.address, &linked.keys);
        let (_client, receivers) = linked.connect(config);
        let connection = connected(&linked.stream);
        connection.encoder_failed(Eye::Right);
        let (width, height) = connection.picture;
        let wanted = format!("the PC cannot encode H.265 at {width}x{height} for the right eye");
        let reason = ended(&receivers).expect("a reason");
        assert!(reason.starts_with(&wanted), "{reason}");
        assert_eq!(linked.next(), FromSession::Waiting);
    }

    #[test]
    fn a_stopping_session_leaves_the_headset_reconnecting() {
        let mut linked = Linked::new(None);
        assert_eq!(linked.next(), FromSession::Waiting);
        let config = client_config(linked.address, &linked.keys);
        let (_client, receivers) = linked.connect(config);
        linked.stream.end();
        drop(linked);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receivers.events.recv_timeout(left) {
                Ok(ClientEvent::LinkLost) => break,
                Ok(ClientEvent::Closed(cause)) => panic!("the headset gave up: {cause:?}"),
                Ok(_) => {}
                Err(error) => panic!("the headset was not told: {error}"),
            }
        }
    }

    #[test]
    fn kestrel_server_settings_apply_to_the_next_headset() {
        let mut linked = Linked::new(None);
        assert_eq!(linked.next(), FromSession::Waiting);
        linked.send(&ToSession::Stream(StreamDefaults {
            bitrate_mbps: Some(40),
            foveation: "light".into(),
            ten_bit: false,
        }));
        let config = client_config(linked.address, &linked.keys);
        wait_until("the settings on the link", || {
            linked.stream.state.options().bitrate_bps == Some(40_000_000)
        });
        let (_client, _receivers) = linked.connect(config);
        let connection = connected(&linked.stream);
        assert_eq!(connection.encoder_config().bitrate, 40_000_000);
        assert_eq!(
            connection.session().settings().foveation,
            Some(Thousandths(800))
        );
    }

    #[test]
    fn a_headset_with_another_display_is_saved_for_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let file = DisplayFile::in_dir(dir.path());
        let mut linked = Linked::new(Some(file.clone()));
        assert_eq!(linked.next(), FromSession::Waiting);
        let config = client_config(linked.address, &linked.keys);
        let first = linked.connect(config.clone());
        let saved = Display {
            eye_width: 1832,
            eye_height: 1920,
            refresh_millihertz: Some(90_000),
            ..Display::default()
        };
        wait_until("the saved display", || {
            file.load().unwrap().as_ref() == Some(&saved)
        });
        drop(first);
        assert_eq!(linked.next(), FromSession::Waiting);

        let mut larger = config;
        larger.view_size = ViewSize {
            width: 2160,
            height: 2160,
        };
        let (_client, _receivers) = linked.connect(larger);
        assert_eq!(linked.next(), FromSession::DisplayChanged);
        assert_eq!(
            connected(&linked.stream).session().settings().view_size,
            Some(ViewSize {
                width: 1832,
                height: 1920
            })
        );
        wait_until("the new display saved", || {
            file.load().unwrap().map(|display| display.eye_width) == Some(2160)
        });
    }

    #[test]
    fn a_headset_with_another_ipd_changes_the_display() {
        let dir = tempfile::tempdir().unwrap();
        let file = DisplayFile::in_dir(dir.path());
        let mut linked = Linked::new(Some(file.clone()));
        assert_eq!(linked.next(), FromSession::Waiting);
        let mut config = client_config(linked.address, &linked.keys);
        config.ipd_micrometers = Some(68_000);
        let (_client, _receivers) = linked.connect(config);
        assert_eq!(linked.next(), FromSession::DisplayChanged);
        wait_until("the IPD saved", || {
            file.load()
                .unwrap()
                .and_then(|display| display.ipd_micrometers)
                == Some(68_000)
        });
    }

    #[test]
    fn controllers_reach_monado_and_haptics_reach_the_headset() {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let mut config = client_config(server.local_addr(), &keys);
        config.capabilities.tracking = TrackingSet::all();
        let (client, receivers) = Client::connect(config).expect("client starts");
        let options = StreamOptions {
            finger_tracking: true,
            ..StreamOptions::default()
        };
        let stream = start(unlinked(server), options);
        wait_for_connected(&receivers);
        let connection = connected(&stream);
        wait_until("a clock sync", || {
            connection.session().clock_offset().is_some()
        });

        let pose = Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.3, 1.0, -0.2],
        };
        let input = ControllerInput {
            time: 0,
            hand: Hand::Right,
            buttons: Buttons::PRIMARY_CLICK,
            trigger: 0.0,
            squeeze: 1.0,
            thumbstick: [0.0, -1.0],
        };
        let mut joints = [HandJoint::default(); HAND_JOINT_COUNT];
        joints[25] = HandJoint {
            position: [120, -45, -800],
            orientation: [0, 0, 0, 32_767],
            radius: 50,
        };
        let flags = PoseFlags::POSITION_VALID | PoseFlags::LINEAR_VELOCITY_VALID;
        wait_until("the controller in Monado's state", || {
            let time = XrClock::monotonic().now();
            let records = [
                InputRecord::ControllerPose(ControllerPose {
                    time,
                    hand: Hand::Right,
                    flags,
                    grip: pose,
                    aim: pose,
                    velocity: Velocity {
                        linear: [0.0, 0.0, -1.5],
                        angular: [0.0; 3],
                    },
                }),
                InputRecord::ControllerInput(ControllerInput { time, ..input }),
                InputRecord::HandJoints(HandJoints {
                    time,
                    hand: Hand::Right,
                    flags: HandJointFlags::ACTIVE,
                    joints,
                }),
            ];
            client.send_input(&records).expect("input sent");
            let controllers = controllers();
            controllers.input(Hand::Right).is_some()
                && controllers.predict(Hand::Right, 0).flags == flags
                && controllers.joints(Hand::Right, monotonic_ns().cast_signed()) == Some(joints)
        });
        let hand = crate::hand_joints(crate::ffi::ControllerHand::Right);
        assert!(hand.active);
        assert_eq!(hand.joints[25].pose.position, [0.012, -0.0045, -0.08]);
        assert_eq!(hand.joints[25].radius_m, 0.005);
        let grip = crate::predicted_controller_poses(crate::ffi::ControllerHand::Right, 0).grip;
        assert!(grip.linear_velocity_valid && !grip.angular_velocity_valid);
        assert_eq!(grip.linear_velocity, [0.0, 0.0, -1.5]);
        let state = controllers().input(Hand::Right).expect("buttons arrived");
        assert_eq!(
            (state.buttons, state.squeeze, state.thumbstick),
            (input.buttons, input.squeeze, input.thumbstick)
        );

        let vibration = Haptics {
            hand: Hand::Right,
            duration_ns: -1,
            frequency_hz: 0.0,
            amplitude: 0.5,
        };
        stream.send_haptics(&vibration);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match receivers.events.recv_timeout(left) {
                Ok(ClientEvent::Haptics(haptics)) => break assert_eq!(haptics, vibration),
                Ok(_) => {}
                Err(error) => panic!("no haptics: {error}"),
            }
        }
    }

    fn hello(width: u16, height: u16) -> Hello {
        Hello {
            version: ProtocolVersion::CURRENT,
            capabilities: Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::REED_SOLOMON_GF16,
                tracking: TrackingSet::empty(),
                audio: AudioSet::empty(),
            },
            device_name: None,
            view_size: ViewSize { width, height },
            refresh_rates_millihertz: vec![72_000, 90_000],
            vendor_id: None,
            display_refresh_millihertz: None,
            foveation: None,
            codec: None,
            blend: BlendSet::empty(),
            eye_fovs: None,
            ipd_micrometers: None,
        }
    }

    fn display_of(width: u16, height: u16) -> Display {
        Display::of(&hello(width, height))
    }

    #[test]
    fn stream_follows_the_headset_eye_size_rounded_to_even() {
        let config = stream_config(&display_of(2161, 2160), |width, height, _| {
            Some((width, height))
        });
        assert_eq!(
            config,
            StreamConfig {
                eye_width: 2160,
                eye_height: 2160,
                refresh_millihertz: 90_000,
                alpha_blend: false,
            }
        );
        assert_eq!(
            settings(
                &config,
                StreamOptions::default(),
                FOVEATION,
                Codec::H265,
                None,
                None
            ),
            Settings {
                codec: Some(Codec::H265),
                view_size: Some(ViewSize {
                    width: 2160,
                    height: 2160
                }),
                refresh_millihertz: Some(90_000),
                bitrate_bps: Some(60_000_000),
                bitrate_mode: Some(BitrateMode::Adaptive),
                microphone: None,
                foveation: Some(Thousandths::ONE),
                fovea: Some(Thousandths(150)),
                fixed_gaze: Some(GazeOffset::default()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn the_default_bitrate_is_two_thirds_of_a_megabit_per_frame() {
        let at = |refresh_millihertz| {
            let config = StreamConfig {
                eye_width: 2160,
                eye_height: 2160,
                refresh_millihertz,
                alpha_blend: false,
            };
            settings(
                &config,
                StreamOptions::default(),
                FOVEATION,
                Codec::H265,
                None,
                None,
            )
            .bitrate_bps
        };
        assert_eq!(at(72_000), Some(48_000_000));
        assert_eq!(at(90_000), Some(60_000_000));
        assert_eq!(at(120_000), Some(80_000_000));
        assert_eq!(at(144_000), Some(96_000_000));
        let set = StreamOptions {
            bitrate_bps: Some(70_000_000),
            ..StreamOptions::default()
        };
        let config = stream_config(&display_of(2160, 2160), |width, height, _| {
            Some((width, height))
        });
        assert_eq!(
            settings(&config, set, FOVEATION, Codec::H265, None, None).bitrate_bps,
            Some(70_000_000)
        );
        let args = Args::try_parse_from(["kestrel-session", "--bitrate", "70"]).unwrap();
        assert_eq!(args.bitrate, Some(70));
    }

    #[test]
    fn ten_bit_streams_only_where_both_sides_have_it() {
        let eight = CodecSet::H265;
        let both = CodecSet::H265 | CodecSet::H265_10BIT;
        // A headset or PC without 10-bit leaves it out of the shared set, as
        // older peers do, and asking for it changes nothing.
        for asked in [None, Some(Codec::H265), Some(Codec::H265TenBit)] {
            for ten_bit in [false, true] {
                assert_eq!(stream_codec(eight, asked, ten_bit), Codec::H265);
            }
        }
        // A headset that leaves the bit depth to the PC gets the PC's.
        assert_eq!(stream_codec(both, None, true), Codec::H265TenBit);
        assert_eq!(stream_codec(both, None, false), Codec::H265);
        // A headset that asks gets what it asks for.
        for ten_bit in [false, true] {
            assert_eq!(
                stream_codec(both, Some(Codec::H265TenBit), ten_bit),
                Codec::H265TenBit
            );
            assert_eq!(stream_codec(both, Some(Codec::H265), ten_bit), Codec::H265);
        }
        // A codec the PC does not stream leaves the choice to it.
        assert_eq!(
            stream_codec(both | CodecSet::H264, Some(Codec::H264), true),
            Codec::H265TenBit
        );

        let ten_bit = |args: &[&str]| {
            Args::try_parse_from([&["kestrel-session"], args].concat())
                .map(|args| args.ten_bit)
                .ok()
        };
        assert_eq!(ten_bit(&[]), Some(true));
        assert_eq!(ten_bit(&["--ten-bit", "off"]), Some(false));
        assert_eq!(ten_bit(&["--ten-bit", "on"]), Some(true));
    }

    #[test]
    fn foveation_is_off_a_level_or_a_share_from_one_half() {
        let parse = |value| {
            Args::try_parse_from(["kestrel-session", "--foveation", value])
                .map(|args| args.foveation)
                .ok()
                .flatten()
        };
        assert_eq!(StreamOptions::default().foveation, Thousandths::ONE);
        assert_eq!(parse("off"), Some(Thousandths::ONE));
        assert_eq!(parse("light"), Some(Thousandths(800)));
        assert_eq!(parse("medium"), Some(Thousandths(750)));
        assert_eq!(parse("strong"), Some(Thousandths(700)));
        assert_eq!(parse("0.65"), Some(Thousandths(650)));
        assert_eq!(parse("0.5"), Some(Thousandths(500)));
        for wrong in ["0.4", "1.2", "heavy", ""] {
            assert_eq!(parse(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn identity_comes_from_hello_and_fits_monado() {
        let frame = Hello {
            device_name: Some("SteamVR/OpenXR : cv".into()),
            vendor_id: Some(0x28de),
            ..hello(2160, 2160)
        };
        assert_eq!(
            headset_identity(&Display::of(&frame)),
            HeadsetIdentity {
                name: "SteamVR/OpenXR : cv".into(),
                vendor_id: 0x28de,
                has_vendor_id: true,
            }
        );
        assert_eq!(
            headset_identity(&display_of(2160, 2160)),
            HeadsetIdentity {
                name: String::new(),
                vendor_id: 0,
                has_vendor_id: false,
            }
        );
        let long = Hello {
            device_name: Some("é".repeat(200)),
            ..hello(2160, 2160)
        };
        let name = headset_identity(&Display::of(&long)).name;
        assert_eq!(name.len(), 254, "cut before the two-byte character at 254");
    }

    #[test]
    fn views_come_from_hello_or_fall_back_to_monados() {
        let left = Fov {
            angle_left: -0.9,
            angle_right: 0.75,
            angle_up: 0.8,
            angle_down: -0.95,
        };
        let right = Fov {
            angle_left: -0.75,
            angle_right: 0.9,
            ..left
        };
        let views = |eye_fovs, ipd_micrometers| {
            headset_views(&Display::of(&Hello {
                eye_fovs,
                ipd_micrometers,
                ..hello(2160, 2160)
            }))
        };

        let sent = views(Some([left, right]), Some(64_500));
        assert!(sent.has_fovs);
        assert_eq!(sent.fovs[0].angle_left, -0.9);
        assert_eq!(sent.fovs[1].angle_right, 0.9);
        assert!((sent.ipd_m - 0.0645).abs() < 1e-7);

        // A headset of protocol 1.8 or older names neither.
        let none = views(None, None);
        assert!(!none.has_fovs);
        assert_eq!(none.ipd_m, DEFAULT_IPD_M);

        let backwards = Fov {
            angle_left: 0.75,
            angle_right: -0.9,
            ..left
        };
        let wide = Fov {
            angle_up: 1.6,
            ..left
        };
        let unknown = Fov {
            angle_down: f32::NAN,
            ..left
        };
        for fov in [backwards, wide, unknown] {
            assert!(!views(Some([left, fov]), None).has_fovs, "{fov:?}");
        }
        assert_eq!(views(None, Some(0)).ipd_m, DEFAULT_IPD_M);
        assert_eq!(views(None, Some(200_000)).ipd_m, DEFAULT_IPD_M);
    }

    #[test]
    fn the_stream_runs_at_the_display_rate_the_headset_names() {
        let rate = |display: Option<u32>, offered: &[u32]| {
            stream_config(
                &Display::of(&Hello {
                    display_refresh_millihertz: display,
                    foveation: None,
                    refresh_rates_millihertz: offered.to_vec(),
                    ..hello(2160, 2160)
                }),
                |width, height, _| Some((width, height)),
            )
            .refresh_millihertz
        };
        assert_eq!(rate(Some(120_000), &[72_000, 90_000]), 120_000);
        assert_eq!(rate(Some(120_000), &[]), 120_000);
        // A headset of protocol 1.4 or older names no current rate.
        assert_eq!(rate(None, &[120_000]), 120_000);
        assert_eq!(rate(None, &[72_000, 90_000, 120_000]), 90_000);
        assert_eq!(rate(None, &[]), 90_000);
        assert_eq!(rate(Some(0), &[72_000]), 72_000);
        assert_eq!(rate(Some(5_000_000), &[]), 90_000);
        assert_eq!(rate(None, &[0]), 90_000);
    }

    #[test]
    fn the_stream_follows_the_headsets_display_rate() {
        let keys = paired_keys();
        let server =
            Server::bind(server_config(loopback(), keys.server.clone())).expect("server binds");
        let mut config = client_config(server.local_addr(), &keys);
        config.display_refresh_millihertz = Some(120_000);
        let (client, receivers) = Client::connect(config).expect("client starts");
        let (daemon, session_end) = UnixStream::pair().expect("socket pair");
        let listening = Listening {
            server: Arc::new(Mutex::new(server)),
            link: Some(SessionLink::new(session_end)),
        };
        let stream = start(listening, StreamOptions::default());
        wait_for_connected(&receivers);
        let connection = connected(&stream);
        assert_eq!(connection.config.refresh_millihertz, 120_000);
        assert_eq!(connection.encoder_config().frame_rate, 120);
        assert_eq!(connection.encoder_config().max_frame_rate, 144);
        wait_until("a clock sync", || {
            connection.session().clock_offset().is_some()
        });

        // The user switched the headset to 90 Hz.
        let clock = XrClock::monotonic();
        let deadline = Instant::now() + TIMEOUT;
        let answer = loop {
            let now = clock.now();
            client
                .send_display_timing(DisplayTiming {
                    predicted_display_time: now,
                    predicted_display_period_ns: 11_111_111,
                    latch_time: now,
                })
                .expect("display timing sent");
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the stream kept its rate");
            match receivers.events.recv_timeout(Duration::from_millis(10)) {
                Ok(ClientEvent::Settings(settings)) => break settings,
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(error) => panic!("client stopped: {error}"),
            }
        };
        assert_eq!(answer.refresh_millihertz, Some(90_000));
        assert_eq!(
            connection.session().settings().refresh_millihertz,
            Some(90_000)
        );
        assert_eq!(
            frame_pacer()
                .predict(monotonic_ns().cast_signed())
                .refresh_millihertz,
            90_000
        );

        let reports = BufReader::new(daemon).lines().map(|line| {
            kestrel_session_link::decode::<FromSession>(&line.expect("readable"))
                .expect("a message")
        });
        let rates: Vec<u32> = reports
            .filter_map(|message| match message {
                FromSession::Settings(settings) => Some(settings.refresh_millihertz),
                _ => None,
            })
            .take(2)
            .collect();
        assert_eq!(rates, [120_000, 90_000]);
    }

    #[test]
    fn the_eye_size_is_lowered_to_what_the_encoder_takes() {
        let mut asked = None;
        let config = stream_config(&display_of(4320, 4320), |width, height, frame_rate| {
            asked = Some((width, height, frame_rate));
            Some((4206, 4206))
        });
        assert_eq!(asked, Some((4320, 4320, 90)));
        assert_eq!((config.eye_width, config.eye_height), (4206, 4206));
        // A size the encoder cannot take at all is left for the encoder to
        // refuse with its reason.
        let config = stream_config(&display_of(4320, 4320), |_, _, _| None);
        assert_eq!((config.eye_width, config.eye_height), (4320, 4320));
    }

    #[test]
    fn missing_eye_size_falls_back_to_quest_2() {
        let config = stream_config(&display_of(0, 1920), |width, height, _| {
            Some((width, height))
        });
        assert_eq!((config.eye_width, config.eye_height), (1832, 1920));
    }
}
