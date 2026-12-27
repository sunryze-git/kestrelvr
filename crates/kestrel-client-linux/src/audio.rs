//! Audio output: plays the server's audio stream through PipeWire and tells
//! the server when its samples play.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kestrel_audio::pipewire::Playback;
use kestrel_audio::{Playout, PlayoutMark};
use kestrel_client_core::AudioLink;
use kestrel_proto::control::AudioSet;
use kestrel_proto::feedback::AudioPlayback;
use kestrel_transport::{XrClock, monotonic_ns};

/// How often the buffer's state is logged while audio plays.
const LOG_INTERVAL: Duration = Duration::from_secs(5);

/// How often the audio thread checks whether it should stop.
const POLL: Duration = Duration::from_millis(50);

/// The playback stream and the buffer it plays from.
#[derive(Debug)]
pub struct Audio {
    playout: Arc<Mutex<Playout>>,
    playback: Playback,
}

impl Audio {
    /// Starts the playback stream on `target`, or on the default output,
    /// playing `buffer` behind the newest packet. Logs why and returns
    /// `None` if PipeWire is not there.
    pub fn start(buffer: Duration, target: Option<&str>) -> Option<Self> {
        let started = Playout::new(buffer)
            .map_err(|error| error.to_string())
            .and_then(|playout| {
                let playout = Arc::new(Mutex::new(playout));
                Playback::start("KestrelVR", target, Arc::clone(&playout))
                    .map(|playback| Self { playout, playback })
                    .map_err(|error| error.to_string())
            });
        match started {
            Ok(audio) => {
                tracing::info!(
                    "playing audio through PipeWire, {} ms behind the stream",
                    buffer.as_millis()
                );
                Some(audio)
            }
            Err(error) => {
                tracing::warn!("audio is off: {error}");
                None
            }
        }
    }

    /// The audio set to offer the server.
    pub fn capabilities(audio: Option<&Self>) -> AudioSet {
        audio.map_or_else(AudioSet::empty, |_| AudioSet::OUTPUT)
    }

    /// Plays `link`'s packets and reports their play times on a thread
    /// that runs until the client stops or the returned [`Playing`] is
    /// dropped.
    pub fn play(self, link: AudioLink, clock: XrClock) -> Option<Playing> {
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
/// waits for it, so that it no longer reads the clock, which in OpenXR mode
/// calls into the runtime.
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
