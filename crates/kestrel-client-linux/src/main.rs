//! `kestrel-client`: the KestrelVR client on Linux. It presents the stream
//! in a headset through OpenXR, as on the Steam Frame, shows both eyes in a
//! desktop window, or runs headless and prints statistics.

mod audio;
mod console;
mod controls;
mod headless;
mod microphone;
mod openxr;
mod pacer;
mod poses;
mod snapshot;
mod telemetry;
mod window;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{ArgGroup, Parser};
use kestrel_client::{Client, DecoderFactory, State};
#[cfg(feature = "ffmpeg")]
use kestrel_decode::ffmpeg::FfmpegDecoder;
#[cfg(feature = "v4l2")]
use kestrel_decode::v4l2::{V4l2Decoder, V4l2Options};
#[cfg(any(feature = "ffmpeg", feature = "v4l2"))]
use kestrel_decode::{Codec, DecodeError, Decoder};
use kestrel_proto::ViewSize;
use kestrel_proto::control::{AudioSet, Capabilities, CodecSet, FecSet, TrackingSet};
use kestrel_transport::{ClientConfig, ClientKeys, XrClock, keys};
use tracing_subscriber::EnvFilter;

use crate::audio::{Audio, Playing};
use crate::microphone::Microphone;
use crate::poses::DesktopPoses;
use crate::telemetry::Telemetry;

#[derive(Debug, Parser)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is an independent command-line flag"
)]
#[command(version, about, group(ArgGroup::new("console").args(["headless", "openxr"])))]
struct Args {
    /// Server address as HOST:PORT.
    server: String,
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
    /// Eye size in pixels to ask the server for, such as 2160x2160. The
    /// default is the Quest 2's.
    #[arg(long, value_name = "SIZE", default_value = "1832x1920", value_parser = parse_view_size, conflicts_with = "openxr")]
    view_size: ViewSize,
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
    /// Do not offer the microphone to the server. Without this, the server
    /// can turn it on; it is off until then.
    #[arg(long)]
    no_microphone: bool,
    /// PipeWire node to record the microphone from, by name, instead of
    /// the default input.
    #[arg(long, value_name = "NODE", conflicts_with = "no_microphone")]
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
        let microphone = if self.no_microphone {
            AudioSet::empty()
        } else {
            AudioSet::MICROPHONE
        };
        Audio::capabilities(audio) | microphone
    }

    /// Follows the server's microphone setting on `client`, unless the
    /// microphone is not offered. Drop the result after the client.
    fn microphone(&self, client: &Client, clock: XrClock) -> Option<Microphone> {
        if self.no_microphone {
            return None;
        }
        Microphone::start(client.microphone(), self.microphone_input.clone(), clock)
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let server = resolve(&args.server)?;
    let (codecs, decoders) = decoders()?;
    let telemetry = Telemetry::new(args.stats_json.as_deref(), args.frames)?;
    if args.openxr {
        return openxr::run(&args, server, codecs, decoders, telemetry);
    }

    let clock = XrClock::monotonic();
    let audio = args.audio();
    let mut config = client_config(
        &args,
        server,
        Capabilities {
            codecs,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: TrackingSet::all(),
            audio: args.audio_set(audio.as_ref()),
        },
        args.view_size,
        vec![72_000, 90_000, 120_000],
    )?;
    config.device_name = Some("Desktop client".into());
    config.clock = clock.clone();
    let mut client = connect(config, decoders)?;
    let _playing = play(audio, &mut client, clock.clone());
    let _microphone = args.microphone(&client, clock.clone());
    if args.headless {
        let poses = DesktopPoses::new(
            args.motion,
            Arc::default(),
            Arc::default(),
            args.press_buttons,
        );
        headless::run(client, clock, poses, telemetry, args.snapshot)
    } else {
        let scripts = window::Scripts {
            motion: args.motion,
            press_buttons: args.press_buttons,
        };
        window::run(client, clock, scripts, telemetry, args.server)
    }
}

/// The connection settings every mode shares.
fn client_config(
    args: &Args,
    server: SocketAddr,
    capabilities: Capabilities,
    view_size: ViewSize,
    refresh_rates_millihertz: Vec<u32>,
) -> anyhow::Result<ClientConfig> {
    let keys = ClientKeys::open(&keys::default_dir()?)?;
    let mut config = ClientConfig::new(
        server,
        capabilities,
        view_size,
        refresh_rates_millihertz,
        keys,
    );
    config.server_address.clone_from(&args.server);
    config.pair = args.pair;
    // Keep trying until the user stops the client.
    config.reconnect_window = Duration::MAX;
    if let Some(port) = args.udp_port {
        let any: IpAddr = match server {
            SocketAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            SocketAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        config.udp_bind = SocketAddr::new(any, port);
    }
    config.advertised_udp_port = args.advertise_udp_port;
    Ok(config)
}

/// Starts the client, telling the user how to pair if the server does not
/// know this client.
fn connect(config: ClientConfig, decoders: DecoderFactory) -> anyhow::Result<Client> {
    match Client::connect(config, decoders) {
        Ok(client) => Ok(client),
        Err(kestrel_client::Error::Transport(kestrel_transport::Error::NotPaired { address })) => {
            bail!(
                "not paired with {address}; run `kestrel-client --pair {address}` and enter the \
                 code on the PC"
            )
        }
        Err(error) => Err(error).context("cannot start the client"),
    }
}

/// The codecs this build decodes and the factory that opens their decoders.
#[cfg(any(feature = "ffmpeg", feature = "v4l2"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "a build without a decoder fails here instead"
)]
fn decoders() -> anyhow::Result<(CodecSet, DecoderFactory)> {
    let factory: DecoderFactory = Arc::new(open_decoder);
    Ok((CodecSet::H264 | CodecSet::H265, factory))
}

#[cfg(not(any(feature = "ffmpeg", feature = "v4l2")))]
fn decoders() -> anyhow::Result<(CodecSet, DecoderFactory)> {
    bail!(
        "this kestrel-client was built without a video decoder; build kestrel-client-linux with \
         the ffmpeg or v4l2 feature"
    )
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

fn resolve(server: &str) -> anyhow::Result<SocketAddr> {
    let mut addresses = server
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve {server:?}; give the server as HOST:PORT"))?;
    match addresses.next() {
        Some(address) => Ok(address),
        None => bail!("{server:?} resolves to no address"),
    }
}
