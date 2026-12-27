//! Audio output through AAudio: plays the PC's audio stream and tells the
//! PC when its samples play. [`AAudio`] also starts the
//! [`microphone`](crate::microphone).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kestrel_audio::aaudio::Playback;
use kestrel_audio::{Playout, PlayoutMark};
use kestrel_client::lobby::driver::StreamAudio;
use kestrel_client_core::{AudioLink, MicrophoneLink};
use kestrel_proto::feedback::AudioPlayback;
use kestrel_transport::{XrClock, monotonic_ns};

use crate::microphone::Microphone;

/// How often the buffer's state is logged while audio plays.
const LOG_INTERVAL: Duration = Duration::from_secs(5);

/// How often the audio thread checks whether it should stop.
const POLL: Duration = Duration::from_millis(50);

/// The headset's default output and input through AAudio.
#[derive(Debug)]
pub struct AAudio;

impl StreamAudio for AAudio {
    type Output = Output;
    type Playing = Playing;
    type Microphone = Microphone;

    fn open_output(&self, buffer: Duration) -> Option<Output> {
        Output::start(buffer)
    }

    fn play(&self, output: Output, link: AudioLink, clock: XrClock) -> Option<Playing> {
        output.play(link, clock)
    }

    fn start_microphone(&self, link: MicrophoneLink, clock: XrClock) -> Option<Microphone> {
        Microphone::start(link, clock)
    }
}

/// The playback stream and the buffer it plays from.
#[derive(Debug)]
pub struct Output {
    playout: Arc<Mutex<Playout>>,
    playback: Playback,
}

impl Output {
    /// Starts the playback stream on the default output, playing `buffer`
    /// behind the newest packet. Logs why and returns `None` if AAudio
    /// opens no stream.
    fn start(buffer: Duration) -> Option<Self> {
        let started = Playout::new(buffer).and_then(|playout| {
            let playout = Arc::new(Mutex::new(playout));
            Playback::start(Arc::clone(&playout)).map(|playback| Self { playout, playback })
        });
        match started {
            Ok(output) => {
                tracing::info!(
                    "playing audio through AAudio, {} ms behind the stream",
                    buffer.as_millis()
                );
                Some(output)
            }
            Err(error) => {
                tracing::warn!("audio is off: {error}");
                None
            }
        }
    }

    /// Plays `link`'s packets and reports their play times on a thread
    /// that runs until the client stops or the returned [`Playing`] is
    /// dropped.
    fn play(self, link: AudioLink, clock: XrClock) -> Option<Playing> {
        let stop = Arc::new(AtomicBool::new(false));
        let spawned = thread::Builder::new()
            .name("kestrel-audio-in".into())
            .spawn({
                let stop = Arc::clone(&stop);
                move || self.receive(&link, &clock, &stop)
            });
        match spawned {
            Ok(thread) => Some(Playing {
                stop,
                thread: Some(thread),
            }),
            Err(error) => {
                tracing::warn!("audio is off: cannot start its thread: {error}");
                None
            }
        }
    }

    fn receive(&self, link: &AudioLink, clock: &XrClock, stop: &AtomicBool) {
        let mut reported = None;
        let mut logged = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let packet = match link.packets.recv_timeout(POLL) {
                Ok(packet) => packet,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let mark = {
                let mut playout = self.playout.lock().unwrap_or_else(PoisonError::into_inner);
                playout.push(packet.sequence, packet.timestamp, &packet.opus);
                playout.mark()
            };
            if let Some(mark) = mark
                && reported != Some(mark)
            {
                reported = Some(mark);
                if let Err(error) = link.send_playback(playback(mark, clock)) {
                    tracing::debug!("audio playback report not sent: {error}");
                }
            }
            if logged.elapsed() >= LOG_INTERVAL {
                logged = Instant::now();
                self.log();
            }
        }
    }

    fn log(&self) {
        let stats = self
            .playout
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stats();
        #[expect(
            clippy::cast_precision_loss,
            reason = "a device delay in nanoseconds is exact enough in an f64"
        )]
        let output_ms = self.playback.output_delay_ns() as f64 / 1e6;
        tracing::info!(
            buffer_ms = format_args!("{:.1}", stats.level_ms),
            output_ms = format_args!("{output_ms:.1}"),
            rate_ppm = format_args!("{:+.0}", (stats.rate - 1.0) * 1e6),
            received = stats.received,
            concealed = stats.concealed,
            late = stats.late,
            underruns = stats.underruns,
            skipped = stats.skipped,
            playing = stats.playing,
            "audio"
        );
    }
}

/// The thread that plays the audio stream. Dropping it stops the thread and
/// waits for it, so that it no longer reads the clock, which calls into the
/// OpenXR runtime.
#[derive(Debug)]
pub struct Playing {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `mark` with its play time on the headset's `XrTime` clock.
fn playback(mark: PlayoutMark, clock: &XrClock) -> AudioPlayback {
    let ahead_ns = i64::try_from(mark.played_ns).unwrap_or(i64::MAX)
        - i64::try_from(monotonic_ns()).unwrap_or(i64::MAX);
    AudioPlayback {
        timestamp: mark.timestamp,
        played: clock.now() + ahead_ns,
    }
}
