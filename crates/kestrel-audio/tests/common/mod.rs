//! What the audio loopback tests share: the test signal, its checks and
//! a server and client joined through `kestrel-netsim` relays on 127.0.0.1.
//!
//! The left channel is a steady 440 Hz tone, checked for gaps in every
//! 10 ms window. The right channel is a 1 kHz burst every 500 ms, whose
//! onsets give the delay from capture to playback.

#![allow(dead_code, reason = "each test binary uses a different part")]

use std::collections::VecDeque;
use std::f64::consts::TAU;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kestrel_audio::{PACKET_FRAMES, Packet, Packetizer, Playout, PlayoutMark, SAMPLE_RATE};
use kestrel_netsim::{Impairment, TcpProxy, UdpProxy};
use kestrel_proto::ViewSize;
use kestrel_proto::control::{
    AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, Settings, TrackingSet,
};
use kestrel_transport::{
    AudioPacket, Client, ClientConfig, ClientEvent, ClientKeys, ClientReceivers, Server,
    ServerConfig, ServerEvent, ServerKeys, ServerSession, monotonic_ns,
};
use tempfile::TempDir;

pub const SECONDS: usize = 8;
pub const TARGET: Duration = Duration::from_millis(30);
/// Frames per capture and per output callback, as a PipeWire quantum.
pub const QUANTUM: usize = 256;
const TONE_HZ: f64 = 440.0;
const BURST_HZ: f64 = 1000.0;
pub const BURST_EVERY: usize = SAMPLE_RATE as usize / 2;
const BURST_FRAMES: usize = SAMPLE_RATE as usize / 20;
/// The first second settles Opus, the buffer and the rate.
pub const WARM_UP_FRAMES: usize = SAMPLE_RATE as usize;
/// Behind a lost packet, the buffer needs the next one about 10 ms after
/// it arrives on time. A packet that arrives more than this after its last
/// sample was captured, as when the host does not run the test's threads
/// in time, can underrun the buffer while it works as intended.
pub const LATE_DELIVERY_NS: u64 = 10_000_000;

fn localhost() -> SocketAddr {
    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)
}

fn capabilities() -> Capabilities {
    Capabilities {
        codecs: CodecSet::H265,
        fec: FecSet::REED_SOLOMON_GF16,
        tracking: TrackingSet::empty(),
        audio: AudioSet::OUTPUT | AudioSet::MICROPHONE,
    }
}

/// Sample `n` of the captured signal, left and right.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
pub fn signal(n: usize) -> [f32; 2] {
    let time = n as f64 / f64::from(SAMPLE_RATE);
    let tone = 0.5 * (TAU * TONE_HZ * time).sin();
    let burst = if n % BURST_EVERY < BURST_FRAMES {
        0.5 * (TAU * BURST_HZ * time).sin()
    } else {
        0.0
    };
    [tone as f32, burst as f32]
}

pub fn sleep_until(deadline: Instant) {
    if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
        thread::sleep(wait);
    }
}

pub fn frames_ns(frames: u64) -> u64 {
    frames * 1_000_000_000 / u64::from(SAMPLE_RATE)
}

/// A session between a server and a client whose datagrams lose `loss` in
/// both directions, with the microphone on.
pub struct Link {
    pub client: Client,
    pub receivers: ClientReceivers,
    pub session: ServerSession,
    pub server_events: std::sync::mpsc::Receiver<ServerEvent>,
    pub udp: UdpProxy,
    _server: Server,
    _tcp: TcpProxy,
    _dirs: [TempDir; 2],
}

impl Link {
    pub fn new(loss: f64, seed: u64) -> Self {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let server_keys = ServerKeys::open(dirs[0].path()).unwrap();
        let client_keys = ClientKeys::open(dirs[1].path()).unwrap();
        server_keys
            .add_headset(client_keys.public_key(), Some("audio test"))
            .unwrap();

        let udp = UdpProxy::new(seed).unwrap();
        let impairment = Impairment {
            loss,
            ..Impairment::default()
        };
        udp.set_downstream(impairment);
        udp.set_upstream(impairment);
        let server_key = server_keys.public_key();
        let mut config = ServerConfig::new(localhost(), capabilities(), server_keys);
        config.advertised_udp_port = Some(udp.client_side().port());
        let server = Server::bind(config).unwrap();
        udp.set_server(server.udp_addr());
        let tcp = TcpProxy::new(server.local_addr()).unwrap();
        client_keys
            .add_server(&tcp.addr().to_string(), None, server_key)
            .unwrap();

        let mut config = ClientConfig::new(
            tcp.addr(),
            capabilities(),
            ViewSize {
                width: 64,
                height: 64,
            },
            Vec::new(),
            client_keys,
        );
        config.udp_bind = localhost();
        config.advertised_udp_port = Some(udp.server_side().port());
        let (client, receivers) = Client::connect(config).unwrap();
        udp.set_client(client.local_udp_addr());
        let (session, server_events) = server
            .accept()
            .unwrap()
            .accept(Settings {
                codec: Some(Codec::H265),
                view_size: Some(ViewSize {
                    width: 64,
                    height: 64,
                }),
                refresh_millihertz: Some(90_000),
                bitrate_bps: Some(10_000_000),
                bitrate_mode: Some(BitrateMode::Fixed),
                microphone: Some(true),
                ..Default::default()
            })
            .unwrap();
        loop {
            match receivers.events.recv_timeout(Duration::from_secs(10)) {
                Ok(ClientEvent::Connected { .. }) => break,
                Ok(_) => {}
                Err(error) => panic!("no session: {error}"),
            }
        }
        Self {
            client,
            receivers,
            session,
            server_events,
            udp,
            _server: server,
            _tcp: tcp,
            _dirs: dirs,
        }
    }
}

/// What a run measured.
#[derive(Debug)]
pub struct Run {
    pub stats: kestrel_audio::PlayoutStats,
    /// 10 ms windows of the tone whose fit to a sine leaves an error under
    /// 20 dB below the tone.
    pub broken_windows: usize,
    pub windows: usize,
    /// Capture to playback of each burst onset whose packet arrived, in ms.
    pub onset_latency_ms: Vec<f64>,
    /// Capture to playback from the reports the receiving side gets, in ms.
    pub report_latency_ms: Vec<f64>,
    pub datagrams_dropped: u64,
    pub delivery: Delivery,
}

/// Capture time of each packet's first sample, by timestamp.
pub type Captured = Arc<Mutex<VecDeque<(u32, u64)>>>;

/// Captures the signal in real time for [`SECONDS`] in [`QUANTUM`]s on a
/// thread, encodes it and passes each packet to `send`.
pub fn capture(
    mut packetizer: Packetizer,
    captured: &Captured,
    mut send: impl FnMut(Packet<'_>) + Send + 'static,
) -> JoinHandle<()> {
    let captured = Arc::clone(captured);
    thread::spawn(move || {
        let start = Instant::now();
        let start_ns = monotonic_ns();
        let total = SECONDS * SAMPLE_RATE as usize;
        for first in (0..total).step_by(QUANTUM) {
            let due = Duration::from_nanos(frames_ns((first + QUANTUM) as u64));
            sleep_until(start + due);
            let samples: Vec<f32> = (first..first + QUANTUM).flat_map(signal).collect();
            let captured_ns = start_ns + frames_ns(first as u64);
            packetizer
                .push(&samples, captured_ns, |packet| {
                    captured
                        .lock()
                        .unwrap()
                        .push_back((packet.timestamp, packet.captured_ns));
                    send(packet);
                })
                .unwrap();
        }
    })
}

/// When the sample at `timestamp` was captured, if it was recently.
pub fn captured_at(captured: &Captured, timestamp: u32) -> Option<u64> {
    let &(first, captured_ns) = captured
        .lock()
        .unwrap()
        .iter()
        .find(|(first, _)| (timestamp.wrapping_sub(*first) as usize) < PACKET_FRAMES)?;
    Some(captured_ns + frames_ns(u64::from(timestamp.wrapping_sub(first))))
}

/// What arrived at the receiving side.
#[derive(Debug, Default)]
pub struct Delivery {
    /// How long after its last sample's capture each packet arrived.
    pub delay_ns: Vec<u64>,
    pub sequences: Vec<u32>,
}

impl Delivery {
    /// Packets that reached the buffer more than [`LATE_DELIVERY_NS`]
    /// after their last sample was captured.
    pub fn late(&self) -> usize {
        self.delay_ns
            .iter()
            .filter(|&&ns| ns > LATE_DELIVERY_NS)
            .count()
    }

    /// The longest time from a packet's last sample to its arrival, in ms.
    #[allow(clippy::cast_precision_loss)]
    pub fn max_delay_ms(&self) -> f64 {
        self.delay_ns.iter().copied().max().unwrap_or(0) as f64 / 1e6
    }

    /// Whether the packet with the onset of burst `burst` arrived. Without
    /// it, the burst plays too quietly at first to time its onset.
    fn has_onset(&self, burst: usize) -> bool {
        let sequence = u32::try_from(burst * BURST_EVERY / PACKET_FRAMES).unwrap();
        self.sequences.contains(&sequence)
    }

    /// Bursts after the warm-up whose onset was lost.
    fn lost_onsets(&self) -> usize {
        (WARM_UP_FRAMES / BURST_EVERY..SECONDS * SAMPLE_RATE as usize / BURST_EVERY)
            .filter(|&burst| !self.has_onset(burst))
            .count()
    }

    /// Gaps of two or more packets lost in a row.
    pub fn double_losses(&self) -> usize {
        let mut sequences = self.sequences.clone();
        sequences.sort_unstable();
        sequences
            .windows(2)
            .filter(|pair| pair[1].wrapping_sub(pair[0]) > 2)
            .count()
    }
}

/// Pushes the packets `next` returns into `playout` until `stop` is set.
pub fn receive(
    playout: &Arc<Mutex<Playout>>,
    captured: &Captured,
    stop: &Arc<AtomicBool>,
    mut next: impl FnMut() -> Option<AudioPacket> + Send + 'static,
) -> JoinHandle<Delivery> {
    let playout = Arc::clone(playout);
    let captured = Arc::clone(captured);
    let stop = Arc::clone(stop);
    thread::spawn(move || {
        let mut delivery = Delivery::default();
        while !stop.load(Ordering::Relaxed) {
            if let Some(packet) = next() {
                let arrived_ns = monotonic_ns();
                let captured_ns = captured_at(&captured, packet.timestamp).unwrap();
                let last_captured_ns = captured_ns + frames_ns(PACKET_FRAMES as u64);
                delivery
                    .delay_ns
                    .push(arrived_ns.saturating_sub(last_captured_ns));
                delivery.sequences.push(packet.sequence);
                playout.lock().unwrap_or_else(PoisonError::into_inner).push(
                    packet.sequence,
                    packet.timestamp,
                    &packet.opus,
                );
            }
        }
        delivery
    })
}

/// Pulls `playout` in [`QUANTUM`]s on its own clock for [`SECONDS`], as an
/// audio output would, and passes each new mark to `on_mark`.
pub fn play(playout: &Mutex<Playout>, mut on_mark: impl FnMut(PlayoutMark)) -> Played {
    let mut played = Played {
        samples: Vec::new(),
        quantum_ns: Vec::new(),
    };
    let mut last_mark = None;
    let start = Instant::now();
    let start_ns = monotonic_ns();
    let mut out = vec![0.0; 2 * QUANTUM];
    let pulls = (SECONDS * SAMPLE_RATE as usize) / QUANTUM;
    for pull in 0..pulls {
        let at = Duration::from_nanos(frames_ns((pull * QUANTUM) as u64));
        sleep_until(start + at);
        let played_ns = start_ns + u64::try_from(at.as_nanos()).unwrap();
        let mut playout = playout.lock().unwrap();
        playout.pull(&mut out, played_ns);
        let mark = playout.mark();
        drop(playout);
        if let Some(mark) = mark
            && last_mark != Some(mark)
        {
            last_mark = Some(mark);
            on_mark(mark);
        }
        played.samples.extend_from_slice(&out);
        played.quantum_ns.push(played_ns);
    }
    played
}

/// What the output played: interleaved samples and the time of each
/// [`QUANTUM`].
pub struct Played {
    pub samples: Vec<f32>,
    pub quantum_ns: Vec<u64>,
}

impl Played {
    /// Counts broken tone windows after the warm-up, and all windows.
    pub fn tone_windows(&self) -> (usize, usize) {
        let left: Vec<f64> = self
            .samples
            .iter()
            .step_by(2)
            .map(|&s| f64::from(s))
            .collect();
        broken_tone_windows(&left[WARM_UP_FRAMES..])
    }

    /// Delay of each burst onset after the warm-up from its capture, for a
    /// capture whose first sample was taken at `capture_start_ns`. Leaves
    /// out the onsets `delivery` lost.
    pub fn onset_latency_ms(&self, capture_start_ns: u64, delivery: &Delivery) -> Vec<f64> {
        let right: Vec<f64> = self
            .samples
            .iter()
            .skip(1)
            .step_by(2)
            .map(|&s| f64::from(s))
            .collect();
        // Output sample n plays at the time of its pull plus its offset.
        let play_time_ns =
            |n: usize| self.quantum_ns[n / QUANTUM] + frames_ns((n % QUANTUM) as u64);
        #[allow(clippy::cast_precision_loss)]
        onsets(&right, WARM_UP_FRAMES)
            .into_iter()
            .filter_map(|n| {
                let played_ns = play_time_ns(n);
                // Bursts start every BURST_EVERY captured samples.
                let burst = (played_ns.saturating_sub(capture_start_ns)) * u64::from(SAMPLE_RATE)
                    / 1_000_000_000
                    / BURST_EVERY as u64;
                let (burst, latency_ms) = (0..=burst).rev().find_map(|burst| {
                    let onset_ns = capture_start_ns + frames_ns(burst * BURST_EVERY as u64);
                    let latency_ns = played_ns.checked_sub(onset_ns)?;
                    (latency_ns < 400_000_000).then_some((burst, latency_ns as f64 / 1e6))
                })?;
                delivery
                    .has_onset(usize::try_from(burst).unwrap())
                    .then_some(latency_ms)
            })
            .collect()
    }
}

/// Counts 10 ms windows of `tone` that do not fit a sine at the tone's
/// frequency within 20 dB, and all windows. The output rate differs from
/// 1 by at most 0.5%, which shifts the phase by under 0.15 rad over a
/// window.
fn broken_tone_windows(tone: &[f64]) -> (usize, usize) {
    let mut broken = 0;
    let mut windows = 0;
    for window in tone.as_chunks::<PACKET_FRAMES>().0 {
        windows += 1;
        // Least squares on sin and cos at the tone's frequency.
        let (mut ss, mut sc, mut cc, mut ys, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (n, &y) in window.iter().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let phase = TAU * TONE_HZ * n as f64 / f64::from(SAMPLE_RATE);
            let (s, c) = phase.sin_cos();
            ss += s * s;
            sc += s * c;
            cc += c * c;
            ys += y * s;
            yc += y * c;
        }
        let det = ss * cc - sc * sc;
        let a = (ys * cc - yc * sc) / det;
        let b = (yc * ss - ys * sc) / det;
        let (mut signal, mut error) = (0.0, 0.0);
        for (n, &y) in window.iter().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let phase = TAU * TONE_HZ * n as f64 / f64::from(SAMPLE_RATE);
            let fit = a * phase.sin() + b * phase.cos();
            signal += fit * fit;
            error += (y - fit).powi(2);
        }
        // The tone is 0.5 in amplitude: anything far weaker is a gap.
        #[allow(clippy::cast_precision_loss)]
        let expected = 0.125 * window.len() as f64;
        if signal < expected / 2.0 || error > signal / 100.0 {
            broken += 1;
        }
    }
    (broken, windows)
}

/// Frames where the burst channel rises above 0.1 after at least 100 ms
/// below it.
fn onsets(channel: &[f64], from: usize) -> Vec<usize> {
    let mut quiet = 0;
    let mut found = Vec::new();
    for (n, sample) in channel.iter().enumerate().skip(from) {
        if sample.abs() > 0.1 {
            if quiet >= SAMPLE_RATE as usize / 10 {
                found.push(n);
            }
            quiet = 0;
        } else {
            quiet += 1;
        }
    }
    found
}

pub fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[sorted.len() / 2]
}

/// Prints the run and checks what holds at any loss.
pub fn check(run: &Run, loss: f64) {
    println!(
        "{:.0}% loss: {} datagrams dropped, {:?}, {} of {} tone windows broken, onset latency {:.1} ms p50 ({:.1} to {:.1}), reported latency {:.1} ms p50, delivery {:.1} ms at most",
        loss * 100.0,
        run.datagrams_dropped,
        run.stats,
        run.broken_windows,
        run.windows,
        median(&run.onset_latency_ms),
        run.onset_latency_ms
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min),
        run.onset_latency_ms.iter().copied().fold(0.0, f64::max),
        median(&run.report_latency_ms),
        run.delivery.max_delay_ms(),
    );
    let stats = run.stats;
    assert!(stats.playing);
    // Two packets lost in a row can empty a buffer that holds less than
    // 20 ms of packets, as it does while the rate still settles.
    if run.delivery.late() == 0 {
        assert_eq!(stats.skipped, 0, "{run:?}");
        assert!(
            stats.underruns <= run.delivery.double_losses() as u64,
            "{run:?}"
        );
    }
    // Each burst after the warm-up whose onset arrived. Which bursts lose
    // theirs depends on the seed, and few do at 2% loss.
    assert!(run.delivery.lost_onsets() <= 3, "{run:?}");
    assert!(
        run.onset_latency_ms.len() + run.delivery.lost_onsets() >= 2 * SECONDS - 3,
        "{run:?}"
    );
    for latency in run.onset_latency_ms.iter().chain(&run.report_latency_ms) {
        assert!((20.0..60.0).contains(latency), "{run:?}");
    }
    // The reports measure what the onsets do.
    let difference = median(&run.report_latency_ms) - median(&run.onset_latency_ms);
    assert!(difference.abs() < 1.5, "{run:?}");
    assert!(run.report_latency_ms.len() >= SECONDS - 2, "{run:?}");
}
