//! The PC side of the microphone stream: the "KestrelVR headset
//! microphone" source and the jitter buffer that feeds it with the
//! headset's packets.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use kestrel_audio::pipewire::{SOURCE_DESCRIPTION, SOURCE_NODE_NAME, VirtualSource, pull_from};
use kestrel_audio::{Playout, PlayoutMark, PlayoutStats, SAMPLE_RATE};
use kestrel_proto::control::AudioSet;
use kestrel_transport::AudioPacket;
use tracing::info;

/// How far the source plays behind the newest packet, as on the headset.
const BUFFER: Duration = Duration::from_millis(30);

/// The buffer the source plays from, while the source exists.
static RECEIVER: Mutex<Option<Receiver>> = Mutex::new(None);

#[derive(Debug)]
struct Receiver {
    playout: Arc<Mutex<Playout>>,
    last_mark: Option<PlayoutMark>,
    /// The headset's latest capture report: a decoded timestamp and when
    /// its sample was captured, on the server's clock.
    capture: Option<(u32, u64)>,
}

/// The source. Dropping it removes the source.
#[derive(Debug)]
pub struct MicrophoneSource {
    source: Option<VirtualSource>,
}

impl MicrophoneSource {
    /// Creates the source. It plays silence until the headset sends its
    /// microphone, which it does only while the microphone is on.
    ///
    /// # Errors
    ///
    /// Fails if PipeWire is not running or the decoder cannot start.
    pub fn start() -> Result<Self> {
        let playout = Arc::new(Mutex::new(
            Playout::new(BUFFER).context("cannot create the Opus decoder")?,
        ));
        let source = VirtualSource::start(
            SOURCE_NODE_NAME,
            SOURCE_DESCRIPTION,
            pull_from(Arc::clone(&playout)),
        )
        .context("cannot create the PipeWire source")?;
        *receiver() = Some(Receiver {
            playout,
            last_mark: None,
            capture: None,
        });
        info!("created the PipeWire source \"{SOURCE_DESCRIPTION}\" ({SOURCE_NODE_NAME})");
        Ok(Self {
            source: Some(source),
        })
    }

    /// The audio set to offer headsets.
    pub fn capabilities(source: Option<&Self>) -> AudioSet {
        source.map_or_else(AudioSet::empty, |_| AudioSet::MICROPHONE)
    }
}

impl Drop for MicrophoneSource {
    fn drop(&mut self) {
        drop(self.source.take());
        *receiver() = None;
        info!("removed the PipeWire source");
    }
}

/// Buffers a packet of the microphone stream. Returns the latency from
/// the headset capturing a sample to the source taking it into the PC's
/// audio graph, when the source has moved on to a new mark and the headset
/// has reported a capture time.
pub fn receive(packet: &AudioPacket) -> Option<u64> {
    let mut receiver = receiver();
    let receiver = receiver.as_mut()?;
    let mark = {
        let mut playout = lock(&receiver.playout);
        playout.push(packet.sequence, packet.timestamp, &packet.opus);
        playout.mark()?
    };
    if receiver.last_mark == Some(mark) {
        return None;
    }
    receiver.last_mark = Some(mark);
    let (timestamp, captured_ns) = receiver.capture?;
    latency_ns(mark, timestamp, captured_ns)
}

/// Takes the headset's report that it captured the sample decoded at
/// `timestamp` at `captured_ns`, on the server's clock.
pub fn captured(timestamp: u32, captured_ns: u64) {
    if let Some(receiver) = receiver().as_mut() {
        receiver.capture = Some((timestamp, captured_ns));
    }
}

/// What became of the headset's packets, while the source exists.
pub fn stats() -> Option<PlayoutStats> {
    receiver()
        .as_ref()
        .map(|receiver| lock(&receiver.playout).stats())
}

/// From the capture of the sample at `mark` to the source playing it, with
/// the capture time carried along the stream's sample clock from the
/// report's sample. The headset's audio clock drifts from the PC's by
/// parts per million, which is microseconds over the second between
/// reports.
fn latency_ns(mark: PlayoutMark, timestamp: u32, captured_ns: u64) -> Option<u64> {
    let frames = i64::from(mark.timestamp.wrapping_sub(timestamp).cast_signed());
    let sample_ns = captured_ns
        .cast_signed()
        .checked_add(frames * 1_000_000_000 / i64::from(SAMPLE_RATE))?;
    mark.played_ns
        .cast_signed()
        .checked_sub(sample_ns)
        .and_then(|latency| u64::try_from(latency).ok())
}

fn receiver() -> MutexGuard<'static, Option<Receiver>> {
    RECEIVER.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_follows_the_sample_clock_from_the_report() {
        let mark = PlayoutMark {
            timestamp: 48_480,
            played_ns: 2_050_000_000,
        };
        // Reported a second of samples before the mark, captured at 1 s.
        assert_eq!(latency_ns(mark, 480, 1_000_000_000), Some(50_000_000));
        // Across the wrap of the timestamps.
        let wrapped = PlayoutMark {
            timestamp: 480,
            ..mark
        };
        assert_eq!(
            latency_ns(wrapped, 480u32.wrapping_sub(48_000), 1_000_000_000),
            Some(50_000_000)
        );
        // A report from after the mark.
        assert_eq!(latency_ns(mark, 96_480, 2_000_000_000), Some(1_050_000_000));
        // A capture time after the play time cannot be a latency.
        assert_eq!(latency_ns(mark, 48_480, 3_000_000_000), None);
    }
}
