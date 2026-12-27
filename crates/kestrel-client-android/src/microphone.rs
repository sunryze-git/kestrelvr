//! The microphone: records the headset's default input through AAudio
//! while the PC wants it, and sends it as Opus. The input stays closed
//! otherwise, so the system shows no recording.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kestrel_audio::aaudio::Capture;
use kestrel_audio::{CHANNELS, PACKET_FRAMES, Packetizer, Quantum, SAMPLE_RATE, quantum_queue};
use kestrel_client_core::MicrophoneLink;
use kestrel_proto::feedback::AudioCapture;
use kestrel_transport::{XrClock, monotonic_ns};

/// How often the thread checks whether the PC wants the microphone.
const POLL: Duration = Duration::from_millis(50);

/// Quanta waiting for the encoder: about 340 ms at 256 frames.
const QUEUE_QUANTA: usize = 64;

/// How often the input's level is logged while recording.
const LOG_INTERVAL: Duration = Duration::from_secs(5);

/// How often a capture time goes to the PC (protocol.md section 7).
const CAPTURE_REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// Whether a missing microphone permission was logged. `android_main` runs
/// again in the same process when the activity is created again, and the
/// warning appears once per process.
static NO_PERMISSION_LOGGED: AtomicBool = AtomicBool::new(false);

/// The thread that follows the PC's microphone setting. Dropping it closes
/// the input and waits for the thread, so that it no longer reads the
/// clock, which calls into the OpenXR runtime.
#[derive(Debug)]
pub struct Microphone {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Microphone {
    /// Starts following `link`, recording the default input when the PC
    /// turns the microphone on. Without the microphone permission the
    /// thread ends, and logs why the first time in the process.
    /// Logs why and returns `None` if the thread cannot start.
    pub fn start(link: MicrophoneLink, clock: XrClock) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let spawned = thread::Builder::new().name("kestrel-mic".into()).spawn({
            let stop = Arc::clone(&stop);
            move || follow(&link, &clock, &stop)
        });
        match spawned {
            Ok(thread) => Some(Self {
                stop,
                thread: Some(thread),
            }),
            Err(error) => {
                tracing::warn!("the microphone is off: cannot start its thread: {error}");
                None
            }
        }
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How a recording ended.
enum Recorded {
    /// The PC turned the microphone off, the client stopped, or the input
    /// failed in a way that a later recording may not.
    Done,
    /// The app lacks the microphone permission.
    NoPermission(kestrel_audio::Error),
}

/// Records while the PC wants the microphone, until the client stops or
/// the app turns out to lack the permission.
fn follow(link: &MicrophoneLink, clock: &XrClock, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) && !link.is_closed() {
        if !link.is_on() {
            thread::sleep(POLL);
            continue;
        }
        if let Recorded::NoPermission(error) = record(link, clock, stop) {
            if !NO_PERMISSION_LOGGED.swap(true, Ordering::Relaxed) {
                tracing::warn!("{error}; streaming without the microphone");
            }
            return;
        }
    }
}

/// Opens the input, sends what it records until the PC turns the
/// microphone off, and closes it.
fn record(link: &MicrophoneLink, clock: &XrClock, stop: &AtomicBool) -> Recorded {
    let recording = || link.is_on() && !stop.load(Ordering::Relaxed);
    let (quanta, received) = quantum_queue(QUEUE_QUANTA);
    let opened = Packetizer::new().and_then(|packetizer| {
        Capture::start(move |samples, captured_ns| {
            quanta.send(samples, captured_ns);
        })
        .map(|capture| (packetizer, capture))
    });
    let (packetizer, capture) = match opened {
        Ok(opened) => opened,
        Err(error @ kestrel_audio::Error::MicrophonePermission) => {
            return Recorded::NoPermission(error);
        }
        Err(error) => {
            tracing::warn!(
                "cannot record the microphone: {error}; it stays off until the PC turns it on again"
            );
            while recording() {
                thread::sleep(POLL);
            }
            return Recorded::Done;
        }
    };
    tracing::info!("the PC turned the microphone on; recording");
    let mut sender = Sender::new(packetizer);
    let mut logged = Instant::now();
    while recording() {
        match received.recv_timeout(POLL) {
            Ok(quantum) => {
                sender.send(&quantum, link, clock);
                received.recycle(quantum);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if logged.elapsed() >= LOG_INTERVAL {
            logged = Instant::now();
            sender.log(capture.input_delay_ns());
        }
    }
    drop(capture);
    tracing::info!("the microphone is off");
    Recorded::Done
}

/// Encodes recorded quanta and sends the packets and capture reports.
struct Sender {
    packetizer: Packetizer,
    /// When the next quantum should start, to notice dropped ones.
    expected_ns: Option<u64>,
    reported: Option<Instant>,
    /// Since the last log: packets sent, and the sum of squares, peak and
    /// count of the samples.
    packets: u32,
    square_sum: f64,
    peak: f32,
    samples: u64,
}

impl Sender {
    fn new(packetizer: Packetizer) -> Self {
        Self {
            packetizer,
            expected_ns: None,
            reported: None,
            packets: 0,
            square_sum: 0.0,
            peak: 0.0,
            samples: 0,
        }
    }

    fn send(&mut self, quantum: &Quantum, link: &MicrophoneLink, clock: &XrClock) {
        let frames = quantum.samples.len() / CHANNELS;
        // A quantum dropped on the way from the audio thread leaves a gap
        // in capture times.
        if let Some(expected) = self.expected_ns
            && quantum.time_ns > expected + frames_ns(PACKET_FRAMES)
        {
            tracing::debug!("the microphone encoder fell behind; dropped audio");
            self.packetizer.skip(ns_frames(quantum.time_ns - expected));
        }
        self.expected_ns = Some(quantum.time_ns + frames_ns(frames));
        for &sample in &quantum.samples {
            self.square_sum += f64::from(sample) * f64::from(sample);
            self.peak = self.peak.max(sample.abs());
        }
        self.samples += quantum.samples.len() as u64;

        let lookahead = self.packetizer.lookahead();
        let mut sent = 0;
        let pushed = self
            .packetizer
            .push(&quantum.samples, quantum.time_ns, |packet| {
                match link.send(packet.sequence, packet.timestamp, packet.opus) {
                    Ok(()) => sent += 1,
                    Err(error) => tracing::debug!("microphone packet not sent: {error}"),
                }
                if self
                    .reported
                    .is_none_or(|at| at.elapsed() >= CAPTURE_REPORT_INTERVAL)
                {
                    self.reported = Some(Instant::now());
                    // A decoder outputs this packet's first sample at its
                    // timestamp plus the encoder's lookahead.
                    let capture = AudioCapture {
                        timestamp: packet.timestamp.wrapping_add(lookahead),
                        captured: xr_time(packet.captured_ns, clock),
                    };
                    if let Err(error) = link.send_capture(capture) {
                        tracing::debug!("capture report not sent: {error}");
                    }
                }
            });
        self.packets += sent;
        if let Err(error) = pushed {
            tracing::warn!("cannot encode the microphone: {error}");
        }
    }

    /// Logs the level of what was recorded since the last call, in dB
    /// below full scale.
    fn log(&mut self, input_delay_ns: i64) {
        #[expect(
            clippy::cast_precision_loss,
            reason = "sample counts over seconds and delays in nanoseconds fit an f64"
        )]
        let (rms, input_ms) = (
            (self.square_sum / self.samples.max(1) as f64).sqrt(),
            input_delay_ns as f64 / 1e6,
        );
        tracing::info!(
            packets = self.packets,
            rms_dbfs = format_args!("{:.1}", 20.0 * rms.log10()),
            peak_dbfs = format_args!("{:.1}", 20.0 * f64::from(self.peak).log10()),
            input_ms = format_args!("{input_ms:.1}"),
            "microphone"
        );
        self.packets = 0;
        self.square_sum = 0.0;
        self.peak = 0.0;
        self.samples = 0;
    }
}

/// `CLOCK_MONOTONIC` time `ns` on the headset's `XrTime` clock.
fn xr_time(ns: u64, clock: &XrClock) -> i64 {
    let ago_ns = monotonic_ns().saturating_sub(ns);
    clock.now() - i64::try_from(ago_ns).unwrap_or(i64::MAX)
}

fn frames_ns(frames: usize) -> u64 {
    frames as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE)
}

fn ns_frames(ns: u64) -> usize {
    usize::try_from(ns * u64::from(SAMPLE_RATE) / 1_000_000_000).unwrap_or(usize::MAX)
}
