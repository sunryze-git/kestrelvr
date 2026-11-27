//! The PC side of the audio output stream: the "KestrelVR headset" sink and
//! the thread that encodes what apps play into it and sends it to the
//! headset.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};
use kestrel_audio::pipewire::{SINK_DESCRIPTION, SINK_NODE_NAME, VirtualSink};
use kestrel_audio::{
    CHANNELS, PACKET_FRAMES, Packetizer, QuantumReceiver, SAMPLE_RATE, quantum_queue,
};
use kestrel_proto::control::AudioSet;
use tracing::{debug, info, warn};

use crate::STREAM;

/// Quanta waiting for the encoder: about 340 ms at 256 frames. Quanta that
/// find the queue full are dropped and leave a timestamp gap.
const QUEUE_QUANTA: usize = 64;

/// Packets whose capture time is kept, 5 s, to match the headset's
/// playback reports.
const CAPTURES_KEPT: usize = 500;

/// When the first sample of each recent packet was captured.
static CAPTURES: Mutex<Captures> = Mutex::new(Captures::new());

/// The sink and its encoder thread. Dropping it removes the sink.
#[derive(Debug)]
pub struct AudioOutput {
    sink: Option<VirtualSink>,
    encoder: Option<JoinHandle<()>>,
}

impl AudioOutput {
    /// Creates the sink and starts encoding what is played into it. Audio
    /// goes to the current headset while its link is up and it takes audio
    /// output.
    ///
    /// # Errors
    ///
    /// Fails if PipeWire is not running or the encoder cannot start.
    pub fn start() -> Result<Self> {
        let (quanta, received) = quantum_queue(QUEUE_QUANTA);
        let mut packetizer = Packetizer::new().context("cannot create the Opus encoder")?;
        captures().lookahead = packetizer.lookahead();
        let encoder = thread::Builder::new()
            .name("kestrel-audio".into())
            .spawn(move || encode(&received, &mut packetizer))
            .context("cannot start the audio thread")?;
        let sink = VirtualSink::start(
            SINK_NODE_NAME,
            SINK_DESCRIPTION,
            move |samples, cycle_ns| {
                quanta.send(samples, cycle_ns);
            },
        )
        .context("cannot create the PipeWire sink")?;
        info!("created the PipeWire sink \"{SINK_DESCRIPTION}\" ({SINK_NODE_NAME})");
        Ok(Self {
            sink: Some(sink),
            encoder: Some(encoder),
        })
    }

    /// The audio set to offer headsets.
    pub fn capabilities(output: Option<&Self>) -> AudioSet {
        output.map_or_else(AudioSet::empty, |_| AudioSet::OUTPUT)
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        // The sink owns the queue's sender, so the encoder stops after it.
        drop(self.sink.take());
        if let Some(encoder) = self.encoder.take() {
            let _ = encoder.join();
        }
        info!("removed the PipeWire sink");
    }
}

/// When the headset's decoded sample at `timestamp` was captured on the
/// PC, if it was recently.
pub fn captured_ns(timestamp: u32) -> Option<u64> {
    captures().find(timestamp)
}

/// Encodes quanta and sends them to the headset, or skips them while
/// nobody listens, until the sink is gone. Returns each buffer to the
/// sink's callback.
fn encode(quanta: &QuantumReceiver, packetizer: &mut Packetizer) {
    let mut expected_ns = None;
    while let Some(quantum) = quanta.recv() {
        encode_quantum(
            &quantum.samples,
            quantum.time_ns,
            &mut expected_ns,
            packetizer,
        );
        quanta.recycle(quantum);
    }
}

fn encode_quantum(
    samples: &[f32],
    cycle_ns: u64,
    expected_ns: &mut Option<u64>,
    packetizer: &mut Packetizer,
) {
    let frames = samples.len() / CHANNELS;
    // A quantum dropped by the sink's callback leaves a gap in cycle
    // times.
    if let Some(expected) = *expected_ns
        && cycle_ns > expected + frames_ns(PACKET_FRAMES)
    {
        debug!("the audio encoder fell behind; dropped audio");
        packetizer.skip(ns_frames(cycle_ns - expected));
    }
    *expected_ns = Some(cycle_ns + frames_ns(frames));
    let connection = STREAM
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
        .and_then(|stream| stream.connection())
        .filter(|connection| {
            connection.is_link_up()
                && connection
                    .session()
                    .capabilities()
                    .audio
                    .contains(AudioSet::OUTPUT)
        });
    let Some(connection) = connection else {
        packetizer.skip(frames);
        return;
    };
    let session = connection.session();
    let pushed = packetizer.push(samples, cycle_ns, |packet| {
        captures().push(packet.timestamp, packet.captured_ns);
        match session.send_audio(packet.sequence, packet.timestamp, packet.opus) {
            Ok(()) => connection.telemetry().record_audio_packet(),
            Err(error) => debug!("audio packet not sent: {error}"),
        }
    });
    if let Err(error) = pushed {
        warn!("cannot encode audio: {error}");
    }
}

fn frames_ns(frames: usize) -> u64 {
    frames as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE)
}

fn ns_frames(ns: u64) -> usize {
    usize::try_from(ns * u64::from(SAMPLE_RATE) / 1_000_000_000).unwrap_or(usize::MAX)
}

fn captures() -> MutexGuard<'static, Captures> {
    CAPTURES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Capture times of recent packets by timestamp.
#[derive(Debug)]
struct Captures {
    packets: VecDeque<(u32, u64)>,
    /// The encoder's lookahead: the decoded sample at timestamp `t` was
    /// captured at `t - lookahead`.
    lookahead: u32,
}

impl Captures {
    const fn new() -> Self {
        Self {
            packets: VecDeque::new(),
            lookahead: 0,
        }
    }

    fn push(&mut self, timestamp: u32, captured_ns: u64) {
        if self.packets.len() == CAPTURES_KEPT {
            self.packets.pop_front();
        }
        self.packets.push_back((timestamp, captured_ns));
    }

    fn find(&self, decoded_timestamp: u32) -> Option<u64> {
        let sample = decoded_timestamp.wrapping_sub(self.lookahead);
        let &(timestamp, captured_ns) =
            self.packets.iter().rev().find(|&&(timestamp, _)| {
                (sample.wrapping_sub(timestamp) as usize) < PACKET_FRAMES
            })?;
        Some(captured_ns + frames_ns(sample.wrapping_sub(timestamp) as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_reports_find_the_capture_of_their_sample() {
        let mut captures = Captures::new();
        captures.lookahead = 120;
        captures.push(u32::MAX - 479, 1_000_000_000);
        captures.push(0, 1_010_000_000);
        captures.push(480, 1_020_000_000);
        // Sample 600 decodes at timestamp 720: 120 into the third packet.
        assert_eq!(captures.find(720), Some(1_022_500_000));
        // Sample 0 wrapped from the first packet's last.
        assert_eq!(captures.find(119), Some(1_000_000_000 + frames_ns(479)));
        assert_eq!(captures.find(5000), None);
    }
}
