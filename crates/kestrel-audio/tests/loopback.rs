//! The audio output stream end to end: a tone captured in real time on a
//! `kestrel-transport` server, sent through `kestrel-netsim` relays on
//! 127.0.0.1, and played out by a [`Playout`] at the output's own pace.
//!
//! The left channel is a steady 440 Hz tone, checked for gaps in every
//! 10 ms window. The right channel is a 1 kHz burst every 500 ms, whose
//! onsets give the delay from capture to playback.

#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::collections::VecDeque;
use std::f64::consts::TAU;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_audio::{PACKET_FRAMES, Packetizer, Playout, PlayoutStats, SAMPLE_RATE};
use kestrel_netsim::{Impairment, TcpProxy, UdpProxy};
use kestrel_proto::ViewSize;
use kestrel_proto::control::{
    AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, Settings, TrackingSet,
};
use kestrel_proto::feedback::{AudioPlayback, FeedbackRecord};
use kestrel_transport::{
    Client, ClientConfig, ClientEvent, ClientKeys, Server, ServerConfig, ServerEvent, ServerKeys,
    monotonic_ns,
};

const SECONDS: usize = 8;
const TARGET: Duration = Duration::from_millis(30);
/// Frames per capture and per output callback, as a PipeWire quantum.
const QUANTUM: usize = 256;
const TONE_HZ: f64 = 440.0;
const BURST_HZ: f64 = 1000.0;
const BURST_EVERY: usize = SAMPLE_RATE as usize / 2;
const BURST_FRAMES: usize = SAMPLE_RATE as usize / 20;
/// The first second settles Opus, the buffer and the rate.
const WARM_UP_FRAMES: usize = SAMPLE_RATE as usize;
/// Behind a lost packet, the buffer needs the next one about 10 ms after
/// it arrives on time. A packet that arrives more than this after its last
/// sample was captured, as when the host does not run the test's threads
/// in time, can underrun the buffer while it works as intended.
const LATE_DELIVERY_NS: u64 = 10_000_000;

fn localhost() -> SocketAddr {
    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)
}

fn capabilities() -> Capabilities {
    Capabilities {
        codecs: CodecSet::H265,
        fec: FecSet::REED_SOLOMON_GF16,
        tracking: TrackingSet::empty(),
        audio: AudioSet::OUTPUT,
    }
}

/// Sample `n` of the captured signal, left and right.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn signal(n: usize) -> [f32; 2] {
    let time = n as f64 / f64::from(SAMPLE_RATE);
    let tone = 0.5 * (TAU * TONE_HZ * time).sin();
    let burst = if n % BURST_EVERY < BURST_FRAMES {
        0.5 * (TAU * BURST_HZ * time).sin()
    } else {
        0.0
    };
    [tone as f32, burst as f32]
}

fn sleep_until(deadline: Instant) {
    if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
        thread::sleep(wait);
    }
}

#[derive(Debug)]
struct Run {
    stats: PlayoutStats,
    /// 10 ms windows of the tone whose fit to a sine leaves an error under
    /// 20 dB below the tone.
    broken_windows: usize,
    windows: usize,
    /// Capture to playback of each burst onset, in ms.
    onset_latency_ms: Vec<f64>,
    /// Capture to playback from the client's playback reports, in ms.
    report_latency_ms: Vec<f64>,
    datagrams_dropped: u64,
    /// Packets that reached the buffer more than [`LATE_DELIVERY_NS`]
    /// after their last sample was captured.
    late_deliveries: usize,
    /// The longest time from a packet's last sample to its arrival, in ms.
    max_delivery_ms: f64,
}

#[allow(clippy::too_many_lines)]
fn run(loss: f64, seed: u64) -> Run {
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
            microphone: None,
        })
        .unwrap();
    loop {
        match receivers.events.recv_timeout(Duration::from_secs(10)) {
            Ok(ClientEvent::Connected { .. }) => break,
            Ok(_) => {}
            Err(error) => panic!("no session: {error}"),
        }
    }

    // Capture time of each packet's first sample, by timestamp.
    let captured: Arc<Mutex<VecDeque<(u32, u64)>>> = Arc::default();
    let playout = Arc::new(Mutex::new(Playout::new(TARGET).unwrap()));
    let stop = Arc::new(AtomicBool::new(false));
    let receiver = thread::spawn({
        let playout = Arc::clone(&playout);
        let stop = Arc::clone(&stop);
        let captured = Arc::clone(&captured);
        move || {
            let mut delivery_ns = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                if let Ok(packet) = receivers.audio.recv_timeout(Duration::from_millis(50)) {
                    let arrived_ns = monotonic_ns();
                    let captured_ns = captured
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|&&(timestamp, _)| timestamp == packet.timestamp)
                        .map(|&(_, captured_ns)| captured_ns)
                        .unwrap();
                    let last_captured_ns =
                        captured_ns + PACKET_FRAMES as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE);
                    delivery_ns.push(arrived_ns.saturating_sub(last_captured_ns));
                    playout.lock().unwrap_or_else(PoisonError::into_inner).push(
                        packet.sequence,
                        packet.timestamp,
                        &packet.opus,
                    );
                }
            }
            delivery_ns
        }
    });

    let mut packetizer = Packetizer::new().unwrap();
    let lookahead = packetizer.lookahead();
    let capture = thread::spawn({
        let captured = Arc::clone(&captured);
        move || {
            let start = Instant::now();
            let start_ns = monotonic_ns();
            let total = SECONDS * SAMPLE_RATE as usize;
            for first in (0..total).step_by(QUANTUM) {
                let due = Duration::from_nanos(
                    (first + QUANTUM) as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE),
                );
                sleep_until(start + due);
                let samples: Vec<f32> = (first..first + QUANTUM).flat_map(signal).collect();
                let captured_ns = start_ns + first as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE);
                packetizer
                    .push(&samples, captured_ns, |packet| {
                        captured
                            .lock()
                            .unwrap()
                            .push_back((packet.timestamp, packet.captured_ns));
                        session
                            .send_audio(packet.sequence, packet.timestamp, packet.opus)
                            .unwrap();
                    })
                    .unwrap();
            }
            session
        }
    });

    // The output, on its own clock, reports its marks like the client.
    let mut played = Vec::new();
    let mut played_at = Vec::new();
    let mut reports = Vec::new();
    let start = Instant::now();
    let start_ns = monotonic_ns();
    let mut out = vec![0.0; 2 * QUANTUM];
    let pulls = (SECONDS * SAMPLE_RATE as usize) / QUANTUM;
    for pull in 0..pulls {
        let at = Duration::from_nanos(pull as u64 * QUANTUM as u64 * 1_000_000_000 / 48_000);
        sleep_until(start + at);
        let played_ns = start_ns + u64::try_from(at.as_nanos()).unwrap();
        let mut playout = playout.lock().unwrap();
        playout.pull(&mut out, played_ns);
        let mark = playout.mark();
        drop(playout);
        if let Some(mark) = mark
            && reports.last() != Some(&mark)
        {
            reports.push(mark);
            client
                .send_audio_playback(AudioPlayback {
                    timestamp: mark.timestamp,
                    played: i64::try_from(mark.played_ns).unwrap(),
                })
                .unwrap();
        }
        played.extend_from_slice(&out);
        played_at.push(played_ns);
    }
    stop.store(true, Ordering::Relaxed);
    let delivery_ns = receiver.join().unwrap();
    let _session = capture.join().unwrap();
    let stats = playout.lock().unwrap().stats();

    let received_reports: Vec<AudioPlayback> = server_events
        .try_iter()
        .filter_map(|event| match event {
            ServerEvent::Feedback(FeedbackRecord::AudioPlayback(playback)) => Some(playback),
            _ => None,
        })
        .collect();
    let captured = captured.lock().unwrap();
    let report_latency_ms = received_reports
        .iter()
        .filter_map(|report| {
            let sample = report.timestamp.wrapping_sub(lookahead);
            let &(timestamp, captured_ns) = captured
                .iter()
                .find(|(timestamp, _)| sample.wrapping_sub(*timestamp) < 480)?;
            let offset = u64::from(sample.wrapping_sub(timestamp));
            let sample_ns = captured_ns + offset * 1_000_000_000 / u64::from(SAMPLE_RATE);
            #[allow(clippy::cast_precision_loss)]
            let latency = (report.played as f64 - sample_ns as f64) / 1e6;
            Some(latency)
        })
        .collect();

    let left: Vec<f64> = played.iter().step_by(2).map(|&s| f64::from(s)).collect();
    let right: Vec<f64> = played
        .iter()
        .skip(1)
        .step_by(2)
        .map(|&s| f64::from(s))
        .collect();
    let (broken_windows, windows) = broken_tone_windows(&left[WARM_UP_FRAMES..]);

    // Output sample n plays at the time of its pull plus its offset.
    let play_time_ns = |n: usize| {
        played_at[n / QUANTUM] + (n % QUANTUM) as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE)
    };
    let capture_start_ns = captured.front().map(|&(_, ns)| ns).unwrap();
    #[allow(clippy::cast_precision_loss)]
    let onset_latency_ms = onsets(&right, WARM_UP_FRAMES)
        .into_iter()
        .filter_map(|n| {
            let played_ns = play_time_ns(n);
            // Bursts start every BURST_EVERY captured samples.
            let burst = (played_ns.saturating_sub(capture_start_ns)) * u64::from(SAMPLE_RATE)
                / 1_000_000_000
                / BURST_EVERY as u64;
            (0..=burst).rev().find_map(|burst| {
                let onset_ns = capture_start_ns
                    + burst * BURST_EVERY as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE);
                let latency_ns = played_ns.checked_sub(onset_ns)?;
                (latency_ns < 400_000_000).then_some(latency_ns as f64 / 1e6)
            })
        })
        .collect();

    Run {
        stats,
        broken_windows,
        windows,
        onset_latency_ms,
        report_latency_ms,
        datagrams_dropped: udp.downstream_stats().dropped,
        late_deliveries: delivery_ns
            .iter()
            .filter(|&&ns| ns > LATE_DELIVERY_NS)
            .count(),
        #[allow(clippy::cast_precision_loss)]
        max_delivery_ms: delivery_ns.iter().copied().max().unwrap_or(0) as f64 / 1e6,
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

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[sorted.len() / 2]
}

fn check(run: &Run, loss: f64) {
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
        run.max_delivery_ms,
    );
    let stats = run.stats;
    assert!(stats.playing);
    if run.late_deliveries == 0 {
        assert_eq!((stats.underruns, stats.skipped), (0, 0), "{run:?}");
    }
    // Each burst after the warm-up.
    assert!(run.onset_latency_ms.len() >= 2 * SECONDS - 3, "{run:?}");
    for latency in run.onset_latency_ms.iter().chain(&run.report_latency_ms) {
        assert!((20.0..60.0).contains(latency), "{run:?}");
    }
    // The reports measure what the onsets do.
    let difference = median(&run.report_latency_ms) - median(&run.onset_latency_ms);
    assert!(difference.abs() < 1.5, "{run:?}");
    assert!(run.report_latency_ms.len() >= SECONDS - 2, "{run:?}");
}

#[test]
fn a_tone_plays_without_gaps_on_a_clean_link() {
    let run = run(0.0, 1);
    check(&run, 0.0);
    if run.late_deliveries == 0 {
        assert_eq!(run.stats.concealed, 0);
        assert_eq!(run.broken_windows, 0, "{run:?}");
    }
}

#[test]
fn lost_packets_are_concealed_at_2_percent_loss() {
    let run = run(0.02, 2);
    check(&run, 0.02);
    // About 2% of 800 packets.
    assert!((5..=40).contains(&run.stats.concealed), "{run:?}");
    // A concealed packet disturbs the window it falls in and, as Opus
    // fades back in, at most the next.
    assert!(
        run.broken_windows <= 2 * usize::try_from(run.stats.concealed).unwrap(),
        "{run:?}"
    );
}
