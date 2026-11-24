//! Measures transport latency per frame on loopback, from the call to
//! `send_frame` until the client has reassembled the frame and until the app
//! has it, at 90 frames per second. Frames go out unpaced with 10% parity,
//! so the times are the transport's own work.
//!
//! `cargo run --release -p kestrel-transport --example loopback_latency`

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_proto::control::{
    AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, Settings, TrackingSet,
};
use kestrel_proto::frame::{FrameFlags, FrameMetadata};
use kestrel_proto::{Fov, Pose, ViewSize};
use kestrel_transport::{
    Client, ClientConfig, ClientEvent, ClientKeys, Eye, Server, ServerConfig, ServerKeys,
    monotonic_ns,
};

const FRAMES: u32 = 500;
const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 90);

fn main() -> Result<(), Box<dyn Error>> {
    let loopback = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0);
    let capabilities = Capabilities {
        codecs: CodecSet::H265,
        fec: FecSet::REED_SOLOMON_GF16,
        tracking: TrackingSet::all(),
        audio: AudioSet::empty(),
    };
    let dir = tempfile::tempdir()?;
    let server_keys = ServerKeys::open(&dir.path().join("server"))?;
    let client_keys = ClientKeys::open(&dir.path().join("client"))?;
    server_keys.add_headset(client_keys.public_key(), None)?;
    let mut server_config = ServerConfig::new(loopback, capabilities, server_keys.clone());
    server_config.pacing = 0.0;
    server_config.min_parity_ratio = 0.1;
    server_config.max_parity_ratio = 0.1;
    let server = Server::bind(server_config)?;
    client_keys.add_server(
        &server.local_addr().to_string(),
        None,
        server_keys.public_key(),
    )?;
    let mut config = ClientConfig::new(
        server.local_addr(),
        capabilities,
        ViewSize {
            width: 2160,
            height: 2160,
        },
        vec![90_000],
        client_keys,
    );
    config.udp_bind = loopback;
    let (_client, receivers) = Client::connect(config)?;
    let (session, _events) = server.accept()?.accept(Settings {
        codec: Some(Codec::H265),
        view_size: Some(ViewSize {
            width: 2160,
            height: 2160,
        }),
        refresh_millihertz: Some(90_000),
        bitrate_bps: Some(100_000_000),
        bitrate_mode: Some(BitrateMode::Fixed),
    })?;
    while !matches!(receivers.events.recv()?, ClientEvent::Connected { .. }) {}

    println!("frame size | stage | p50 | p90 | p99 | max (microseconds, {FRAMES} frames)");
    for size in [100_000, 500_000] {
        let bitstream = vec![0x5a; size];
        let (mut reassembled, mut delivered) = (Vec::new(), Vec::new());
        let mut next = Instant::now();
        for n in 0..=FRAMES {
            let metadata = FrameMetadata {
                display_time: 0,
                view_pose: Pose::default(),
                fov: Fov::default(),
                flags: if n == 0 {
                    FrameFlags::KEYFRAME
                } else {
                    FrameFlags::empty()
                },
                reference: None,
            };
            let sent = monotonic_ns();
            session.send_frame(Eye::Left, &metadata, &bitstream)?;
            let frame = receivers.left.recv_timeout(Duration::from_secs(1))?;
            let taken = monotonic_ns();
            // The first frame warms up caches and allocations.
            if n > 0 {
                reassembled.push(frame.reassembled.cast_unsigned() - sent);
                delivered.push(taken - sent);
            }
            next += FRAME_INTERVAL;
            thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        for (stage, samples) in [
            ("reassembled", &mut reassembled),
            ("delivered", &mut delivered),
        ] {
            samples.sort_unstable();
            let at = |permille: usize| samples[(samples.len() - 1) * permille / 1000] / 1000;
            println!(
                "{} KB | {stage} | {} | {} | {} | {}",
                size / 1000,
                at(500),
                at(900),
                at(990),
                at(1000)
            );
        }
    }
    Ok(())
}
