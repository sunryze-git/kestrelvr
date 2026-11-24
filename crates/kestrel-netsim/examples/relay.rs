//! Puts relays with a chosen impairment between a client and a running
//! server, for runs of `kestrel-client` against `kestrel-session`.
//!
//! The relays listen on loopback. The server must bind the UDP port given
//! with `--server-udp`. Start it with the printed `--advertise-udp-port`, so
//! that the client's datagrams pass through the UDP relay too, and start
//! `kestrel-client` with the printed arguments.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use kestrel_netsim::{BurstLoss, Impairment, Profile, Stall, TcpProxy, UdpProxy};

#[derive(Parser)]
struct Args {
    /// TCP address of the server.
    #[arg(long)]
    server_tcp: SocketAddr,
    /// UDP address of the server.
    #[arg(long)]
    server_udp: SocketAddr,
    /// Impair both directions as this `kestrel-netsim` profile does, instead
    /// of with the impairment flags.
    #[arg(long, value_parser = parse_profile, conflicts_with_all = ["loss", "burst_loss", "delay_ms", "jitter_ms", "stall_ms", "both_directions"])]
    profile: Option<Profile>,
    /// Probability that a datagram is dropped on its own.
    #[arg(long, default_value_t = 0.0)]
    loss: f64,
    /// Share of datagrams lost in bursts.
    #[arg(long, default_value_t = 0.0, requires = "burst_length")]
    burst_loss: f64,
    /// Mean burst length in datagrams.
    #[arg(long, requires = "burst_loss")]
    burst_length: Option<f64>,
    /// Delay added to every datagram, in milliseconds.
    #[arg(long, default_value_t = 0)]
    delay_ms: u64,
    /// Largest extra random delay, in milliseconds.
    #[arg(long, default_value_t = 0)]
    jitter_ms: u64,
    /// Hold every datagram for this many milliseconds at the start of each
    /// stall period, then release them at once.
    #[arg(long, default_value_t = 0, requires = "stall_period_ms")]
    stall_ms: u64,
    /// Milliseconds from the start of one stall to the next.
    #[arg(long, requires = "stall_ms")]
    stall_period_ms: Option<u64>,
    /// Impair datagrams from the client to the server as well.
    #[arg(long)]
    both_directions: bool,
    /// Seconds to run before printing the datagram counts.
    #[arg(long)]
    seconds: u64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
}

impl Args {
    fn impairment(&self) -> Impairment {
        Impairment {
            loss: self.loss,
            burst: self
                .burst_length
                .map(|length| BurstLoss::with_share(self.burst_loss, length)),
            rate_limit: None,
            delay: Duration::from_millis(self.delay_ms),
            jitter: Duration::from_millis(self.jitter_ms),
            stall: self.stall_period_ms.map(|period_ms| Stall {
                period: Duration::from_millis(period_ms),
                length: Duration::from_millis(self.stall_ms),
            }),
        }
    }
}

fn parse_profile(name: &str) -> Result<Profile, String> {
    Profile::named(name).ok_or_else(|| {
        let names: Vec<_> = Profile::ALL.iter().map(|profile| profile.name).collect();
        format!("no profile {name:?}; the profiles are {}", names.join(", "))
    })
}

fn main() -> Result<()> {
    let args = Args::parse();
    let udp = UdpProxy::new(args.seed).context("cannot bind the UDP relay")?;
    if let Some(profile) = args.profile {
        udp.set_downstream(profile.downstream);
        udp.set_upstream(profile.upstream);
    } else {
        udp.set_downstream(args.impairment());
        if args.both_directions {
            udp.set_upstream(args.impairment());
        }
    }
    udp.set_server(args.server_udp);
    let tcp = TcpProxy::new(args.server_tcp).context("cannot bind the TCP relay")?;

    let client_port = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|socket| socket.local_addr())
        .context("cannot find a free UDP port")?
        .port();
    udp.set_client(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), client_port));

    println!("server: --advertise-udp-port {}", udp.client_side().port());
    println!(
        "kestrel-client {} --udp-port {client_port} --advertise-udp-port {}",
        tcp.addr(),
        udp.server_side().port()
    );
    thread::sleep(Duration::from_secs(args.seconds));
    println!("server to client: {:?}", udp.downstream_stats());
    println!("client to server: {:?}", udp.upstream_stats());
    Ok(())
}
