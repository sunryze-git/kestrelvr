//! `kestrel-client`: the KestrelVR client on Linux. It presents the stream
//! in a headset through OpenXR, as on the Steam Frame, shows both eyes in a
//! desktop window, or runs headless and prints statistics.

mod console;
mod controls;
mod headless;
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
use kestrel_client::{Client, DecoderFactory};
use kestrel_proto::ViewSize;
use kestrel_proto::control::{Capabilities, CodecSet, FecSet, TrackingSet};
use kestrel_transport::{ClientConfig, XrClock};
use tracing_subscriber::EnvFilter;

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
    /// Local UDP port; any free port by default.
    #[arg(long, value_name = "PORT")]
    udp_port: Option<u16>,
    /// UDP port to name to the server, when it reaches this client through
    /// port forwarding or a relay.
    #[arg(long, value_name = "PORT")]
    advertise_udp_port: Option<u16>,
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
    let mut config = client_config(
        &args,
        server,
        Capabilities {
            codecs,
            fec: FecSet::REED_SOLOMON_GF8,
            tracking: TrackingSet::all(),
        },
        // Quest 2 eye size, so servers stream what a headset would get.
        ViewSize {
            width: 1832,
            height: 1920,
        },
        vec![72_000, 90_000, 120_000],
    );
    config.device_name = Some("Desktop client".into());
    config.clock = clock.clone();
    let client = Client::connect(config, decoders).context("cannot start the client")?;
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
) -> ClientConfig {
    let mut config = ClientConfig::new(server, capabilities, view_size, refresh_rates_millihertz);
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
    config
}

/// The codecs this build decodes and the factory that opens their decoders.
#[cfg(feature = "ffmpeg")]
#[expect(
    clippy::unnecessary_wraps,
    reason = "a build without a decoder fails here instead"
)]
fn decoders() -> anyhow::Result<(CodecSet, DecoderFactory)> {
    use kestrel_decode::Decoder;
    use kestrel_decode::ffmpeg::FfmpegDecoder;

    let factory: DecoderFactory = Arc::new(|codec| {
        FfmpegDecoder::new(codec).map(|decoder| Box::new(decoder) as Box<dyn Decoder>)
    });
    Ok((CodecSet::H264 | CodecSet::H265, factory))
}

#[cfg(not(feature = "ffmpeg"))]
fn decoders() -> anyhow::Result<(CodecSet, DecoderFactory)> {
    bail!(
        "this kestrel-client was built without a video decoder; build kestrel-client-linux with \
         the ffmpeg feature"
    )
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
