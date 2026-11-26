//! `kestrel-test-server`: streams moving test content to KestrelVR clients,
//! one at a time, until interrupted.

use std::net::SocketAddr;

use anyhow::Context;
use clap::Parser;
use kestrel_test_server::{Config, TestServer};
use kestrel_transport::{ServerKeys, keys, spawn_terminal_pairing};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// TCP address to listen on. UDP binds the same IP.
    #[arg(long, default_value = "0.0.0.0:9870")]
    listen: SocketAddr,
    /// UDP port to bind instead of a free one.
    #[arg(long, value_name = "PORT", default_value_t = 0)]
    udp_port: u16,
    /// UDP port to name to headsets instead of the bound one, for port
    /// forwarding or relays.
    #[arg(long, value_name = "PORT")]
    advertise_udp_port: Option<u16>,
    /// Per-eye picture size.
    #[arg(long, default_value = "1832x1920", value_parser = parse_size)]
    size: (u32, u32),
    /// Frames per second.
    #[arg(long, default_value_t = 90)]
    refresh: u32,
    /// Bitrate per eye in Mbit/s.
    #[arg(long, default_value_t = 30)]
    bitrate: u64,
    /// Overwrite the slice data of this left-eye frame, to test keyframe
    /// requests.
    #[arg(long, value_name = "INDEX")]
    corrupt_frame: Option<u32>,
    /// Vibrate the controllers in a repeating 4 s pattern: left, right,
    /// left for the shortest time, then right until stopped.
    #[arg(long)]
    vibrate: bool,
    /// Offer H.265 10-bit and stream it to a client that decodes it, unless
    /// the client asks for 8-bit.
    #[arg(long)]
    ten_bit: bool,
    /// Accept a pairing request and read its code from standard input.
    #[arg(long)]
    pair: bool,
}

fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let invalid = || format!("expected WIDTHxHEIGHT with even numbers, got {text:?}");
    let (width, height) = text.split_once('x').ok_or_else(invalid)?;
    let width: u32 = width.parse().map_err(|_| invalid())?;
    let height: u32 = height.parse().map_err(|_| invalid())?;
    if width == 0 || height == 0 || width % 2 == 1 || height % 2 == 1 {
        return Err(invalid());
    }
    Ok((width, height))
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let keys = ServerKeys::open(&keys::default_dir()?)?;
    let mut config = Config::new(args.listen, keys);
    (config.width, config.height) = args.size;
    config.refresh_millihertz = args.refresh * 1000;
    config.bitrate_bps = args.bitrate * 1_000_000;
    config.udp_port = args.udp_port;
    config.advertised_udp_port = args.advertise_udp_port;
    config.corrupt_frame = args.corrupt_frame;
    config.vibrate = args.vibrate;
    config.ten_bit = args.ten_bit;
    let mut server = TestServer::bind(config).context("cannot start the test server")?;
    if args.pair {
        let requests = server.accept_pairing();
        spawn_terminal_pairing(requests).context("cannot start the pairing thread")?;
    }
    tracing::info!(
        "listening on {} (UDP {})",
        server.local_addr(),
        server.udp_addr()
    );
    loop {
        let report = server.serve().context("the session failed")?;
        tracing::info!(
            "sent {} left and {} right frames, {} keyframes; {} keyframe requests; received {} \
             head poses and {} controller poses; sent {} haptics records",
            report.frames_sent[0],
            report.frames_sent[1],
            report.keyframes.len(),
            report.idr_requests.len(),
            report.head_poses,
            report.controller_poses,
            report.haptics_sent
        );
    }
}
