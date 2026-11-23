//! `kestrel-client`: the KestrelVR client on a Linux desktop. It shows both
//! eyes in a window, or runs headless and prints statistics.

mod headless;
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
use clap::Parser;
use kestrel_client::{Client, State};
use kestrel_decode::Decoder;
use kestrel_decode::ffmpeg::FfmpegDecoder;
use kestrel_proto::ViewSize;
use kestrel_proto::control::{Capabilities, CodecSet, FecSet, TrackingSet};
use kestrel_transport::{ClientConfig, ClientKeys, XrClock, keys};
use tracing_subscriber::EnvFilter;

use crate::poses::DesktopPoses;
use crate::telemetry::Telemetry;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Server address as HOST:PORT.
    server: String,
    /// Run without a window and print statistics every second.
    #[arg(long)]
    headless: bool,
    /// With --headless, exit after the first N frames of each eye; the exit
    /// status is nonzero if any of them was not decoded.
    #[arg(long, value_name = "N", requires = "headless")]
    frames: Option<u32>,
    /// With --frames, save the last image of each eye as left.ppm and
    /// right.ppm in DIR.
    #[arg(long, value_name = "DIR", requires = "frames")]
    snapshot: Option<PathBuf>,
    /// Write one JSON object per frame to FILE, with its stage times.
    #[arg(long, value_name = "FILE")]
    stats_json: Option<PathBuf>,
    /// Turn the head slowly from side to side instead of holding it still.
    #[arg(long)]
    motion: bool,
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
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let server = resolve(&args.server)?;
    let clock = XrClock::monotonic();
    let keys = ClientKeys::open(&keys::default_dir()?)?;
    let mut config = ClientConfig::new(
        server,
        Capabilities {
            codecs: CodecSet::H264 | CodecSet::H265,
            fec: FecSet::REED_SOLOMON_GF8,
            tracking: TrackingSet::empty(),
        },
        // Quest 2 eye size, so servers stream what a headset would get.
        ViewSize {
            width: 1832,
            height: 1920,
        },
        vec![72_000, 90_000, 120_000],
        keys,
    );
    config.server_address.clone_from(&args.server);
    config.pair = args.pair;
    config.device_name = Some("Desktop client".into());
    config.clock = clock.clone();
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

    let client = match Client::connect(
        config,
        Arc::new(|codec| {
            FfmpegDecoder::new(codec).map(|decoder| Box::new(decoder) as Box<dyn Decoder>)
        }),
    ) {
        Ok(client) => client,
        Err(kestrel_client::Error::Transport(kestrel_transport::Error::NotPaired { address })) => {
            bail!(
                "not paired with {address}; run `kestrel-client --pair {address}` and enter the \
                 code on the PC"
            )
        }
        Err(error) => return Err(error).context("cannot start the client"),
    };
    let telemetry = Telemetry::new(args.stats_json.as_deref(), args.frames)?;
    if args.headless {
        let poses = DesktopPoses::new(args.motion, Arc::default());
        headless::run(client, clock, poses, telemetry, args.snapshot)
    } else {
        window::run(client, clock, args.motion, telemetry, args.server)
    }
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

fn resolve(server: &str) -> anyhow::Result<SocketAddr> {
    let mut addresses = server
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve {server:?}; give the server as HOST:PORT"))?;
    match addresses.next() {
        Some(address) => Ok(address),
        None => bail!("{server:?} resolves to no address"),
    }
}
