//! `kestrel-client`: the KestrelVR client on Linux. It presents the stream
//! in a headset through OpenXR, as on the Steam Frame, shows both eyes in a
//! desktop window, or runs headless and prints statistics. In the headset
//! without a server it starts in the lobby, where the user picks a PC.

mod audio;
mod console;
mod controls;
mod discover;
mod hand;
mod headless;
mod lobby;
mod microphone;
mod openxr;
mod pacer;
mod poses;
mod snapshot;
mod telemetry;
mod window;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{ArgGroup, Parser};
use kestrel_client::xr::PictureMemory;
use kestrel_client_core::{Client, DecoderFactory, State, settings};
#[cfg(feature = "ffmpeg")]
use kestrel_decode::ffmpeg::FfmpegDecoder;
#[cfg(feature = "v4l2")]
use kestrel_decode::v4l2::{V4l2Decoder, V4l2Options};
#[cfg(any(feature = "ffmpeg", feature = "v4l2"))]
use kestrel_decode::{Codec, DecodeError, Decoder};
use kestrel_proto::ViewSize;
use kestrel_proto::control::{
    AudioSet, BlendSet, Capabilities, CodecSet, FecSet, Settings, TrackingSet,
};
use kestrel_transport::{ClientConfig, ClientKeys, Pair, XrClock, keys};
use tracing_subscriber::EnvFilter;

use crate::audio::{Audio, Playing};
use crate::discover::Target;
use crate::microphone::Microphone;
use crate::poses::{DesktopPoses, Scripts};
use crate::telemetry::Telemetry;

#[derive(Debug, Parser)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent command-line flag"
)]
#[command(version, about, group(ArgGroup::new("console").args(["headless", "openxr"])))]
struct Args {
    /// Server address as HOST:PORT, or the name of a PC that --discover
    /// lists. With --openxr and no server, the headset shows the lobby.
    #[arg(required_unless_present_any = ["discover", "openxr"])]
    server: Option<String>,
    /// List the PCs that advertise KestrelVR on the local network, then
    /// exit.
    #[arg(long, conflicts_with = "server")]
    discover: bool,
    /// Look for PCs only on this network interface, such as wlan0.
    #[arg(long, value_name = "NAME")]
    mdns_interface: Option<String>,
    /// Present in the headset through the OpenXR runtime, with head and
    /// controller tracking, and print statistics every second.
    #[arg(long)]
    openxr: bool,
    /// Run without a window and print statistics every second.
    #[arg(long)]
    headless: bool,
    /// With --headless or --openxr, exit after the first N frames of each
    /// eye; the exit status is nonzero if any of them was not decoded.
    #[arg(long, value_name = "N", requires = "console")]
    frames: Option<u32>,
    /// With --frames, save the last image of each eye as left.ppm and
    /// right.ppm in DIR. With --openxr, the images are read back from the
    /// swapchains.
    #[arg(long, value_name = "DIR", requires = "frames")]
    snapshot: Option<PathBuf>,
    /// With --headless or --openxr, ask the PC for each frame's alpha, so
    /// that the room shows behind frames an app alpha-blends. With --openxr
    /// it takes effect where the runtime shows the room. With --snapshot,
    /// the headless client also saves each eye's alpha as left-alpha.pgm
    /// and right-alpha.pgm.
    #[arg(long, requires = "console")]
    passthrough: bool,
    /// Write one JSON object per frame to FILE, with its stage times.
    #[arg(long, value_name = "FILE")]
    stats_json: Option<PathBuf>,
    /// Turn the head slowly from side to side instead of holding it still.
    #[arg(long, conflicts_with = "openxr")]
    motion: bool,
    /// Press the grips, the triggers and the A, B, X and Y buttons in turn,
    /// one each second for half a second.
    #[arg(long, conflicts_with = "openxr")]
    press_buttons: bool,
    /// Send a tracked eye gaze that circles 14 degrees around straight
    /// ahead every 4 seconds, as eye tracking would, so the PC's foveation
    /// follows it.
    #[arg(long, conflicts_with = "openxr")]
    gaze: bool,
    /// Send active joints for both hands, posed in each controller's grip
    /// space, that close each hand from the thumb to the little finger and
    /// open it again every 2 seconds, as controller hand tracking would.
    #[arg(long, conflicts_with = "openxr")]
    hand_joints: bool,
    /// Eye size in pixels to ask the server for, such as 2160x2160. The
    /// default is the size in the saved stream settings, else the Quest 2's,
    /// 1832x1920.
    #[arg(long, value_name = "SIZE", value_parser = parse_view_size, conflicts_with = "openxr")]
    view_size: Option<ViewSize>,
    /// Local UDP port; any free port by default.
    #[arg(long, value_name = "PORT")]
    udp_port: Option<u16>,
    /// UDP port to name to the server, when it reaches this client through
    /// port forwarding or a relay.
    #[arg(long, value_name = "PORT")]
    advertise_udp_port: Option<u16>,
    /// Pair with the server first: print a code to type on the PC.
    #[arg(long)]
    pair: bool,
    /// Do not play the server's audio.
    #[arg(long)]
    no_audio: bool,
    /// How far audio plays behind the newest packet, in ms. More absorbs
    /// more network jitter.
    #[arg(long, value_name = "MS", default_value_t = 30, value_parser = clap::value_parser!(u64).range(10..=500))]
    audio_buffer: u64,
    /// PipeWire node to play audio on, by name, instead of the default
    /// output.
    #[arg(long, value_name = "NODE")]
    audio_output: Option<String>,
    /// Offer the microphone to the server, which can then turn it on. It
    /// stays off until the server does.
    #[arg(long)]
    microphone: bool,
    /// PipeWire node to record the microphone from, by name, instead of
    /// the default input.
    #[arg(long, value_name = "NODE", requires = "microphone")]
    microphone_input: Option<String>,
}

impl Args {
    /// The audio output these arguments ask for, if any.
    fn audio(&self) -> Option<Audio> {
        if self.no_audio {
            return None;
        }
        Audio::start(
            Duration::from_millis(self.audio_buffer),
            self.audio_output.as_deref(),
        )
    }

    /// The audio set to offer the server, with `audio` the audio output.
    fn audio_set(&self, audio: Option<&Audio>) -> AudioSet {
        let microphone = if self.microphone {
            AudioSet::MICROPHONE
        } else {
            AudioSet::empty()
        };
        Audio::capabilities(audio) | microphone
    }

    /// Follows the server's microphone setting on `client`, unless the
    /// microphone is not offered. Drop the result after the client.
    fn microphone(&self, client: &Client, clock: XrClock) -> Option<Microphone> {
        if !self.microphone {
            return None;
        }
        Microphone::start(client.microphone(), self.microphone_input.clone(), clock)
    }
}

/// The Quest 2's eye size, which the desktop modes ask for by default.
const QUEST_2_EYE_SIZE: ViewSize = ViewSize {
    width: 1832,
    height: 1920,
};

/// The refresh rates a desktop client offers, in millihertz, and the one
/// it uses unless the saved settings choose another.
const DESKTOP_REFRESH_RATES: [u32; 3] = [72_000, 90_000, 120_000];
const DESKTOP_REFRESH_MILLIHERTZ: u32 = 90_000;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let config_dir = keys::default_dir()?;
    let keys = ClientKeys::open(&config_dir)?;
    let choices = saved_choices(&config_dir);
    let Some(server) = &args.server else {
        if args.discover {
            return discover::list(args.mdns_interface.as_deref(), &keys);
        }
        if args.frames.is_some() || args.pair {
            bail!("--frames and --pair need a SERVER; without one, pair and connect in the lobby");
        }
        return lobby::run(&lobby::Setup {
            args: &args,
            decoders: decoders()?,
        });
    };
    let target = Target::resolve(server, args.mdns_interface.as_deref(), &keys)?;
    let decoders = decoders()?;
    let telemetry = Telemetry::new(args.stats_json.as_deref(), args.frames)?;
    if args.openxr {
        return openxr::run(&args, &target, keys, &choices, decoders, telemetry);
    }
    // The window converts pictures in system memory, and headless mode
    // draws nothing.
    let codecs = decoders.codecs(|memory| args.headless || memory == PictureMemory::System);

    let scripts = Scripts {
        motion: args.motion,
        press_buttons: args.press_buttons,
        gaze: args.gaze,
        hand_joints: args.hand_joints,
    };
    let clock = XrClock::monotonic();
    let audio = args.audio();
    let mut config = client_config(
        &args,
        &target,
        keys,
        Capabilities {
            codecs,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: desktop_tracking(scripts),
            audio: args.audio_set(audio.as_ref()),
        },
        &choices,
        QUEST_2_EYE_SIZE,
        DESKTOP_REFRESH_RATES.to_vec(),
    );
    // The desktop sinks tick at the rate the server answers, which a
    // server of protocol 1.5 takes from this.
    config.display_refresh_millihertz = Some(
        choices
            .refresh_millihertz
            .filter(|rate| DESKTOP_REFRESH_RATES.contains(rate))
            .unwrap_or(DESKTOP_REFRESH_MILLIHERTZ),
    );
    config.device_name = Some("Desktop client".into());
    if args.passthrough {
        config.blend = BlendSet::ALPHA_BLEND;
    }
    config.clock = clock.clone();
    let mut client = connect(config, &target, decoders.factory)?;
    let _playing = play(audio, &mut client, clock.clone());
    let _microphone = args.microphone(&client, clock.clone());
    if args.headless {
        let poses = DesktopPoses::new(Arc::default(), Arc::default(), scripts);
        headless::run(client, clock, poses, telemetry, args.snapshot)
    } else {
        window::run(client, clock, scripts, telemetry, target.entered)
    }
}

/// The tracking the desktop modes send: controllers and haptics, the eye
/// gaze with `--gaze` and hand joints with `--hand-joints`.
fn desktop_tracking(scripts: Scripts) -> TrackingSet {
    let mut tracking =
        TrackingSet::CONTROLLER_POSE | TrackingSet::CONTROLLER_INPUT | TrackingSet::HAPTICS;
    tracking.set(TrackingSet::EYE_GAZE, scripts.gaze);
    tracking.set(TrackingSet::HAND_JOINTS, scripts.hand_joints);
    tracking
}

/// The stream settings saved on this headset, or none if they cannot be
/// read.
fn saved_choices(config_dir: &Path) -> Settings {
    match settings::load(config_dir) {
        Ok(choices) => {
            if !choices.is_empty() {
                tracing::info!(
                    "asking the PC for the stream settings in {}",
                    config_dir.join(settings::FILE_NAME).display()
                );
            }
            choices
        }
        Err(error) => {
            tracing::warn!("{error}; streaming with the PC's settings");
            Settings::default()
        }
    }
}

/// The connection settings every mode shares. The saved `choices` are
/// asked for, and `view_size` is the eye size when neither they nor
/// `--view-size` name one.
fn client_config(
    args: &Args,
    target: &Target,
    keys: ClientKeys,
    capabilities: Capabilities,
    choices: &Settings,
    view_size: ViewSize,
    refresh_rates_millihertz: Vec<u32>,
) -> ClientConfig {
    let server = target.address;
    let mut config = ClientConfig::new(
        server,
        capabilities,
        view_size,
        refresh_rates_millihertz,
        keys,
    );
    config.server_address.clone_from(&target.server_address);
    config.server_key = target.key;
    if args.pair {
        config.pair = Pair::Always;
    }
    // Keep trying until the user stops the client.
    config.connect_window = Duration::MAX;
    config.reconnect_window = Duration::MAX;
    if let Some(port) = args.udp_port {
        config.udp_bind = udp_bind(server, port);
    }
    config.advertised_udp_port = args.advertise_udp_port;
    settings::configure(&mut config, choices);
    if let Some(view_size) = args.view_size {
        config.view_size = view_size;
    }
    config
}

/// The local UDP address on `port` for a connection to `server`.
fn udp_bind(server: SocketAddr, port: u16) -> SocketAddr {
    let any: IpAddr = match server {
        SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    SocketAddr::new(any, port)
}

/// Starts the client, telling the user how to pair if the server does not
/// know this client.
fn connect(
    config: ClientConfig,
    target: &Target,
    decoders: DecoderFactory,
) -> anyhow::Result<Client> {
    match Client::connect(config, decoders) {
        Ok(client) => Ok(client),
        Err(kestrel_client_core::Error::Transport(kestrel_transport::Error::NotPaired {
            ..
        })) => {
            let server = &target.entered;
            bail!(
                "not paired with {server}; run `kestrel-client --pair {server}` and enter the \
                 code on the PC"
            )
        }
        Err(error) => Err(error).context("cannot start the client"),
    }
}

/// What this build decodes and the factory that opens its decoders.
#[derive(Clone)]
struct Decoders {
    /// The 8-bit codecs.
    codecs: CodecSet,
    /// Each 10-bit codec, with where its decoder leaves its pictures.
    ten_bit: Vec<(CodecSet, PictureMemory)>,
    factory: DecoderFactory,
}

impl Decoders {
    /// The codecs to offer for a sink that `draws` pictures from a kind of
    /// memory: a 10-bit codec only where the sink draws its decoder's
    /// pictures.
    fn codecs(&self, draws: impl Fn(PictureMemory) -> bool) -> CodecSet {
        self.ten_bit
            .iter()
            .filter(|(_, memory)| draws(*memory))
            .fold(self.codecs, |codecs, (codec, _)| codecs | *codec)
    }
}

#[cfg(any(feature = "ffmpeg", feature = "v4l2"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "a build without a decoder fails here instead"
)]
fn decoders() -> anyhow::Result<Decoders> {
    let main_10 = main_10_memory();
    let (av1, av1_ten_bit) = av1();
    tracing::info!(
        "H.265 Main 10 decoding: {main_10:?}; AV1: {}; AV1 10-bit decoding: {av1_ten_bit:?}",
        !av1.is_empty()
    );
    Ok(Decoders {
        codecs: CodecSet::H264 | CodecSet::H265 | av1,
        ten_bit: [
            (CodecSet::H265_10BIT, main_10),
            (CodecSet::AV1_10BIT, av1_ten_bit),
        ]
        .into_iter()
        .filter_map(|(codec, memory)| Some((codec, memory?)))
        .collect(),
        factory: Arc::new(open_decoder),
    })
}

#[cfg(not(any(feature = "ffmpeg", feature = "v4l2")))]
fn decoders() -> anyhow::Result<Decoders> {
    bail!(
        "this kestrel-client was built without a video decoder; build kestrel-client-linux with \
         the ffmpeg or v4l2 feature"
    )
}

#[cfg(feature = "v4l2")]
fn v4l2_decodes(codec: Codec) -> Result<bool, DecodeError> {
    V4l2Decoder::decodes(codec, &V4l2Options::default())
        .inspect_err(|error| tracing::info!("no V4L2 {codec} check: {error}"))
}

#[cfg(feature = "v4l2")]
fn v4l2_main_10() -> Result<bool, DecodeError> {
    v4l2_decodes(Codec::H265Main10)
}

/// The 8-bit AV1 codec if this build decodes it, and where 10-bit AV1
/// pictures are left if it decodes those. Only the V4L2 backend decodes
/// AV1.
#[cfg(feature = "v4l2")]
fn av1() -> (CodecSet, Option<PictureMemory>) {
    let decodes = |codec| v4l2_decodes(codec).is_ok_and(|decodes| decodes);
    let eight_bit = if decodes(Codec::Av1) {
        CodecSet::AV1
    } else {
        CodecSet::empty()
    };
    let ten_bit = decodes(Codec::Av1TenBit).then_some(PictureMemory::Dmabuf);
    (eight_bit, ten_bit)
}

#[cfg(all(feature = "ffmpeg", not(feature = "v4l2")))]
fn av1() -> (CodecSet, Option<PictureMemory>) {
    (CodecSet::empty(), None)
}

#[cfg(all(feature = "v4l2", not(feature = "ffmpeg")))]
fn main_10_memory() -> Option<PictureMemory> {
    v4l2_main_10()
        .is_ok_and(|main_10| main_10)
        .then_some(PictureMemory::Dmabuf)
}

#[cfg(all(feature = "ffmpeg", not(feature = "v4l2")))]
fn main_10_memory() -> Option<PictureMemory> {
    FfmpegDecoder::decodes_main_10().then_some(PictureMemory::System)
}

/// The V4L2 decoder's answer where it has one, since [`open_decoder`] opens
/// it first.
#[cfg(all(feature = "ffmpeg", feature = "v4l2"))]
fn main_10_memory() -> Option<PictureMemory> {
    match v4l2_main_10() {
        Ok(main_10) => main_10.then_some(PictureMemory::Dmabuf),
        Err(_) => FfmpegDecoder::decodes_main_10().then_some(PictureMemory::System),
    }
}

#[cfg(all(feature = "v4l2", not(feature = "ffmpeg")))]
fn open_decoder(codec: Codec) -> Result<Box<dyn Decoder>, DecodeError> {
    let decoder = V4l2Decoder::open(codec, &V4l2Options::default())?;
    Ok(Box::new(decoder))
}

#[cfg(all(feature = "ffmpeg", not(feature = "v4l2")))]
fn open_decoder(codec: Codec) -> Result<Box<dyn Decoder>, DecodeError> {
    let decoder = FfmpegDecoder::new(codec)?;
    Ok(Box::new(decoder))
}

#[cfg(all(feature = "ffmpeg", feature = "v4l2"))]
fn open_decoder(codec: Codec) -> Result<Box<dyn Decoder>, DecodeError> {
    match V4l2Decoder::open(codec, &V4l2Options::default()) {
        Ok(decoder) => Ok(Box::new(decoder)),
        Err(error) => {
            tracing::info!("{error}; decoding with libavcodec");
            Ok(Box::new(FfmpegDecoder::new(codec)?))
        }
    }
}

/// Plays the client's audio stream on `audio`, if audio is on. Drop the
/// result after the client.
fn play(audio: Option<Audio>, client: &mut Client, clock: XrClock) -> Option<Playing> {
    let link = client.take_audio()?;
    audio?.play(link, clock)
}

/// Prints the pairing code once, when pairing starts.
fn announce_pairing(state: &State, announced: &mut bool) {
    if let State::Pairing(code) = state
        && !*announced
    {
        println!("Pairing code: {code}. Enter it on the PC.");
        *announced = true;
    }
}

fn parse_view_size(text: &str) -> Result<ViewSize, String> {
    let invalid = || format!("expected WIDTHxHEIGHT, got {text:?}");
    let (width, height) = text.split_once('x').ok_or_else(invalid)?;
    Ok(ViewSize {
        width: width.parse().map_err(|_| invalid())?,
        height: height.parse().map_err(|_| invalid())?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoders(ten_bit: Vec<(CodecSet, PictureMemory)>) -> Decoders {
        Decoders {
            codecs: CodecSet::H264 | CodecSet::H265,
            ten_bit,
            factory: Arc::new(|_| Err(DecodeError::Backend("no decoder in this test".to_owned()))),
        }
    }

    #[test]
    fn ten_bit_is_offered_only_where_the_sink_draws_the_decoders_pictures() {
        let eight = CodecSet::H264 | CodecSet::H265;
        let ten = eight | CodecSet::H265_10BIT;
        for memory in [PictureMemory::System, PictureMemory::Dmabuf] {
            let decoders = decoders(vec![(CodecSet::H265_10BIT, memory)]);
            assert_eq!(decoders.codecs(|drawn| drawn == memory), ten);
            assert_eq!(decoders.codecs(|_| false), eight);
            // A sink that draws the other kind of memory cannot show them.
            assert_eq!(decoders.codecs(|drawn| drawn != memory), eight);
        }
        assert_eq!(decoders(Vec::new()).codecs(|_| true), eight);
    }

    #[test]
    fn each_ten_bit_codec_needs_its_own_decoders_memory_drawn() {
        let decoders = decoders(vec![
            (CodecSet::H265_10BIT, PictureMemory::System),
            (CodecSet::AV1_10BIT, PictureMemory::Dmabuf),
        ]);
        let eight = CodecSet::H264 | CodecSet::H265;
        assert_eq!(
            decoders.codecs(|drawn| drawn == PictureMemory::Dmabuf),
            eight | CodecSet::AV1_10BIT
        );
        assert_eq!(
            decoders.codecs(|_| true),
            eight | CodecSet::H265_10BIT | CodecSet::AV1_10BIT
        );
    }
}
