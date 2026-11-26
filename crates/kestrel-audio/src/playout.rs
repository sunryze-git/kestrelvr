//! The receiving side: a jitter buffer that decodes packets in order,
//! conceals lost ones and matches the sender's clock.

use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

use opus::Channels;

use crate::resample::Resampler;
use crate::store::{Inserted, PacketStore};
use crate::{CHANNELS, Error, PACKET_FRAMES, PACKET_SAMPLES, PACKET_STEP, SAMPLE_RATE};

/// Packets further than this from the newest one, 2 s, belong to another
/// stream: the buffer starts over.
const MAX_DISTANCE: u64 = 200;

/// Packets concealed in a row while the buffer is empty before playback
/// stops and the buffer fills again. Opus fades concealed audio out.
const MAX_UNDERRUN_PACKETS: u32 = 3;

/// A gap of more missing packets than this is skipped instead of
/// concealed.
const MAX_CONCEALED_GAP: u64 = 10;

/// Time constant of the filter on the buffer level, in seconds.
const LEVEL_SECONDS: f64 = 2.0;

/// Rate change per frame of filtered level above the target: 10 ms too
/// much speeds playback up by 0.1%.
#[allow(clippy::cast_precision_loss)]
const RATE_GAIN: f64 = 0.001 / PACKET_FRAMES as f64;

/// Largest rate change: 0.5%, about 9 cents of pitch.
const MAX_RATE_CHANGE: f64 = 0.005;

/// Filtered level above the target, in seconds, at which whole packets
/// are dropped, as after a burst that rate changes would take long to
/// work off.
const MAX_EXCESS_SECONDS: f64 = 0.05;

/// How often [`Playout::mark`] moves on.
const MARK_INTERVAL_NS: u64 = 1_000_000_000;

/// What became of the packets so far.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlayoutStats {
    pub received: u64,
    /// Arrived after their turn, or twice.
    pub late: u64,
    /// Played as Opus loss concealment: lost, or not there in time.
    pub concealed: u64,
    /// Times the buffer ran empty while playing.
    pub underruns: u64,
    /// Dropped so that playback starts the target behind the newest
    /// packet or to cut the delay after a burst, or skipped over in a gap
    /// too long to conceal.
    pub skipped: u64,
    /// Buffered audio ahead of the output, filtered over about 2 s.
    pub level_ms: f64,
    /// Input frames played per output frame.
    pub rate: f64,
    pub playing: bool,
}

/// A sample of the stream and when the audio output plays it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayoutMark {
    /// The sample's stream timestamp.
    pub timestamp: u32,
    /// When the output plays it, on the clock passed to [`Playout::pull`].
    pub played_ns: u64,
}

/// Jitter buffer and decoder for one audio stream. The network side
/// [`push`](Self::push)es packets as they arrive and the audio output
/// [`pull`](Self::pull)s samples.
#[derive(Debug)]
pub struct Playout {
    target_frames: f64,
    packets: PacketStore,
    newest: Option<u64>,
    /// The packet to decode next.
    next: Option<u64>,
    playing: bool,
    /// Packets concealed in a row because none had arrived.
    underrun_run: u32,
    decoder: opus::Decoder,
    decoded: Vec<f32>,
    resampler: Resampler,
    /// Filtered level in frames, from the start of playback.
    level: Option<f64>,
    rate: f64,
    stats: PlayoutStats,
    mark: Option<PlayoutMark>,
}

impl Playout {
    /// A buffer that plays `target` behind the newest packet.
    ///
    /// # Errors
    ///
    /// Fails if libopus cannot create the decoder.
    pub fn new(target: Duration) -> Result<Self, Error> {
        Ok(Self {
            target_frames: target.as_secs_f64() * f64::from(SAMPLE_RATE),
            packets: PacketStore::new(),
            newest: None,
            next: None,
            playing: false,
            underrun_run: 0,
            decoder: opus::Decoder::new(SAMPLE_RATE, Channels::Stereo)?,
            decoded: vec![0.0; PACKET_SAMPLES],
            resampler: Resampler::new(),
            level: None,
            rate: 1.0,
            stats: PlayoutStats {
                rate: 1.0,
                ..PlayoutStats::default()
            },
            mark: None,
        })
    }

    /// Takes one packet of the stream.
    pub fn push(&mut self, sequence: u32, timestamp: u32, opus: &[u8]) {
        self.stats.received += 1;
        let extended = self
            .newest
            .map_or(u64::from(sequence) + (1 << 32), |newest| {
                extend(sequence, newest)
            });
        if self
            .newest
            .is_some_and(|newest| newest.abs_diff(extended) > MAX_DISTANCE)
        {
            tracing::debug!("audio sequence jumped to {sequence}; buffering again");
            self.restart();
        }
        if self.next.is_some_and(|next| extended < next) || self.packets.contains(extended) {
            self.stats.late += 1;
            return;
        }
        match self.packets.insert(extended, timestamp, opus) {
            Inserted::Stored => {}
            Inserted::Replaced => self.stats.skipped += 1,
            Inserted::Rejected => {
                self.stats.late += 1;
                return;
            }
        }
        self.newest = Some(self.newest.map_or(extended, |newest| newest.max(extended)));
    }

    /// Fills `out` with interleaved stereo samples, silence while the
    /// buffer fills. `played_ns` is when the output plays `out[0]`, on any
    /// clock the caller keeps; [`mark`](Self::mark) reports on it.
    pub fn pull(&mut self, out: &mut [f32], played_ns: u64) {
        let count = out.len() / CHANNELS;
        if !self.playing && !self.start() {
            out.fill(0.0);
            return;
        }
        while self.playing && self.resampler.needed(count, self.rate) > self.resampler.len() {
            self.decode_next();
        }
        if self
            .mark
            .is_none_or(|mark| played_ns >= mark.played_ns + MARK_INTERVAL_NS)
            && let Some(timestamp) = self.resampler.timestamp()
        {
            self.mark = Some(PlayoutMark {
                timestamp,
                played_ns,
            });
        }
        let written = self.resampler.produce(out, self.rate);
        out[written * CHANNELS..].fill(0.0);
        if self.playing {
            self.follow_level(count);
        }
    }

    /// What became of the packets so far.
    #[must_use]
    pub fn stats(&self) -> PlayoutStats {
        PlayoutStats {
            level_ms: self.level.unwrap_or(0.0) * 1000.0 / f64::from(SAMPLE_RATE),
            rate: self.rate,
            playing: self.playing,
            ..self.stats
        }
    }

    /// The newest sample tied to its play time, renewed about once a
    /// second while playing.
    #[must_use]
    pub fn mark(&self) -> Option<PlayoutMark> {
        self.mark
    }

    /// Starts playback once the target is buffered, the target behind the
    /// newest packet. Older packets are dropped.
    fn start(&mut self) -> bool {
        let (Some(first), Some(newest)) = (self.packets.first(), self.newest) else {
            return false;
        };
        let next = *self.next.get_or_insert(first);
        if self.level_frames(next) < self.target_frames {
            return false;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let behind = (self.target_frames / f64::from(PACKET_STEP)).ceil() as u64;
        let start = next.max((newest + 1).saturating_sub(behind));
        self.stats.skipped += self.packets.drop_before(start) as u64;
        self.next = Some(start);
        self.playing = true;
        self.level = None;
        true
    }

    fn restart(&mut self) {
        self.packets.clear();
        self.newest = None;
        self.next = None;
        self.stop();
    }

    fn stop(&mut self) {
        self.playing = false;
        self.underrun_run = 0;
        self.level = None;
        self.rate = 1.0;
        self.resampler.clear();
    }

    /// Buffered frames from packet `next` on, counting missing packets,
    /// which play as concealment.
    fn level_frames(&self, next: u64) -> f64 {
        let packets = self
            .newest
            .map_or(0, |newest| (newest + 1).saturating_sub(next));
        #[allow(clippy::cast_precision_loss)]
        let frames = (packets * PACKET_FRAMES as u64) as f64;
        frames
    }

    /// Decodes or conceals the next packet into the resampler, or stops
    /// playback when nothing has arrived for too long.
    fn decode_next(&mut self) {
        let Some(next) = self.next else {
            self.stop();
            return;
        };
        // Nothing here logs or allocates: this runs on the audio thread.
        if let Some(stored) = self.packets.take(next) {
            self.underrun_run = 0;
            self.next = Some(next + 1);
            let decoded = self
                .decoder
                .decode_float(&stored.opus, &mut self.decoded, false);
            if matches!(decoded, Ok(PACKET_FRAMES)) {
                self.resampler.push(stored.timestamp, &self.decoded);
            } else {
                self.conceal();
            }
            return;
        }
        if let Some(first) = self.packets.first() {
            let gap = first - next;
            if gap > MAX_CONCEALED_GAP {
                self.stats.skipped += gap;
                self.next = Some(first);
            } else {
                self.next = Some(next + 1);
                self.conceal();
            }
            return;
        }
        if self.underrun_run == 0 {
            self.stats.underruns += 1;
        }
        self.underrun_run += 1;
        if self.underrun_run > MAX_UNDERRUN_PACKETS {
            self.stop();
            return;
        }
        // A packet that comes after its turn is dropped, so the delay
        // stays at the target.
        self.next = Some(next + 1);
        self.conceal();
    }

    fn conceal(&mut self) {
        self.stats.concealed += 1;
        let timestamp = self
            .resampler
            .last_timestamp()
            .map_or(0, |last| last.wrapping_add(PACKET_STEP));
        if self
            .decoder
            .decode_float(&[], &mut self.decoded, false)
            .is_err()
        {
            self.decoded.fill(0.0);
        }
        self.resampler.push(timestamp, &self.decoded);
    }

    /// Filters the buffer level and sets the playback rate from it.
    fn follow_level(&mut self, played: usize) {
        let Some(next) = self.next else {
            return;
        };
        #[allow(clippy::cast_precision_loss)]
        let level = self.resampler.ahead() + self.level_frames(next);
        #[allow(clippy::cast_precision_loss)]
        let weight = (played as f64 / (LEVEL_SECONDS * f64::from(SAMPLE_RATE))).min(1.0);
        let mut filtered = self
            .level
            .map_or(level, |filtered| filtered + (level - filtered) * weight);
        let excess = filtered - self.target_frames;
        if excess > MAX_EXCESS_SECONDS * f64::from(SAMPLE_RATE) && self.packets.take(next).is_some()
        {
            self.next = Some(next + 1);
            self.stats.skipped += 1;
            #[allow(clippy::cast_precision_loss)]
            let dropped = PACKET_FRAMES as f64;
            filtered -= dropped;
        }
        self.level = Some(filtered);
        self.rate = 1.0 + (excess * RATE_GAIN).clamp(-MAX_RATE_CHANGE, MAX_RATE_CHANGE);
    }
}

/// `sequence` extended to 64 bits, choosing the value nearest `reference`.
fn extend(sequence: u32, reference: u64) -> u64 {
    #[allow(clippy::cast_possible_truncation)]
    let low = reference as u32;
    let step = i64::from(sequence.wrapping_sub(low).cast_signed());
    reference.saturating_add_signed(step)
}

/// A playback fill that pulls from `playout`, for the PipeWire and AAudio
/// streams. A callback that finds the buffer locked plays silence instead
/// of waiting; the network thread holds the lock only to store a packet.
pub fn pull_from(playout: Arc<Mutex<Playout>>) -> impl FnMut(&mut [f32], u64) + Send + 'static {
    move |samples, played_ns| match playout.try_lock() {
        Ok(mut playout) => playout.pull(samples, played_ns),
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner().pull(samples, played_ns),
        Err(TryLockError::WouldBlock) => {}
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::*;
    use crate::Packetizer;

    const TARGET: Duration = Duration::from_millis(30);

    /// Packets of a 440 Hz tone, the left channel at half and the right at
    /// a quarter of full scale.
    fn tone_packets(count: usize) -> Vec<(u32, u32, Vec<u8>)> {
        let mut packetizer = Packetizer::new().unwrap();
        let samples: Vec<f32> = (0..count * PACKET_FRAMES)
            .flat_map(|n| {
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let value = (TAU * 440.0 * n as f64 / f64::from(SAMPLE_RATE)).sin() as f32;
                [0.5 * value, 0.25 * value]
            })
            .collect();
        let mut packets = Vec::new();
        packetizer
            .push(&samples, 0, |packet| {
                packets.push((packet.sequence, packet.timestamp, packet.opus.to_vec()));
            })
            .unwrap();
        packets
    }

    fn rms(samples: impl Iterator<Item = f32>) -> f64 {
        let (sum, count) = samples.fold((0.0, 0.0), |(sum, count), sample| {
            (sum + f64::from(sample).powi(2), count + 1.0)
        });
        (sum / count).sqrt()
    }

    #[test]
    fn plays_silence_until_the_target_is_buffered() {
        let packets = tone_packets(50);
        let mut playout = Playout::new(TARGET).unwrap();
        let mut out = vec![1.0; 2 * PACKET_FRAMES];
        for (sequence, timestamp, opus) in &packets[..2] {
            playout.push(*sequence, *timestamp, opus);
        }
        playout.pull(&mut out, 0);
        assert!(out.iter().all(|&sample| sample == 0.0));
        assert!(!playout.stats().playing);

        let mut played = Vec::new();
        for (sequence, timestamp, opus) in &packets[2..] {
            playout.push(*sequence, *timestamp, opus);
            playout.pull(&mut out, 0);
            played.extend_from_slice(&out);
        }
        let stats = playout.stats();
        assert!(stats.playing);
        assert_eq!((stats.concealed, stats.underruns, stats.late), (0, 0, 0));
        // Skip Opus's start-up and the filter's silence.
        let steady = &played[2 * 1000..];
        let left = rms(steady.iter().step_by(2).copied());
        let right = rms(steady.iter().skip(1).step_by(2).copied());
        assert!((left - 0.5 / 2f64.sqrt()).abs() < 0.02, "left RMS {left}");
        assert!(
            (right - 0.25 / 2f64.sqrt()).abs() < 0.02,
            "right RMS {right}"
        );
    }

    #[test]
    fn a_lost_packet_is_concealed_and_a_late_one_dropped() {
        let packets = tone_packets(20);
        let mut playout = Playout::new(TARGET).unwrap();
        let mut out = vec![0.0; 2 * 480];
        for (sequence, timestamp, opus) in packets.iter().filter(|packet| packet.0 != 6) {
            playout.push(*sequence, *timestamp, opus);
            playout.pull(&mut out, 0);
        }
        let (sequence, timestamp, opus) = &packets[6];
        playout.push(*sequence, *timestamp, opus);
        let stats = playout.stats();
        assert_eq!((stats.concealed, stats.late, stats.underruns), (1, 1, 0));
    }

    #[test]
    fn a_dry_buffer_conceals_then_buffers_again() {
        let packets = tone_packets(16);
        let mut playout = Playout::new(TARGET).unwrap();
        for (sequence, timestamp, opus) in &packets[..4] {
            playout.push(*sequence, *timestamp, opus);
        }
        let mut out = vec![0.0; 2 * 480];
        for _ in 0..12 {
            playout.pull(&mut out, 0);
        }
        let stats = playout.stats();
        assert!(!stats.playing);
        assert_eq!(stats.underruns, 1);
        assert_eq!(stats.concealed, u64::from(MAX_UNDERRUN_PACKETS));

        // The concealed packets 4 to 6 come late, and playback starts again
        // the target behind the newest packet, skipping 7 to 12 as the first
        // start skipped 0.
        for (sequence, timestamp, opus) in &packets[4..] {
            playout.push(*sequence, *timestamp, opus);
        }
        playout.pull(&mut out, 0);
        let stats = playout.stats();
        assert!(stats.playing);
        assert_eq!((stats.late, stats.skipped), (3, 7));
    }

    #[test]
    fn a_new_stream_starts_over() {
        let packets = tone_packets(10);
        let mut playout = Playout::new(TARGET).unwrap();
        for (sequence, timestamp, opus) in &packets {
            playout.push(*sequence, *timestamp, opus);
        }
        let mut out = vec![0.0; 2 * 480];
        playout.pull(&mut out, 0);
        assert!(playout.stats().playing);
        for (sequence, timestamp, opus) in &packets {
            playout.push(sequence.wrapping_add(70_000), *timestamp, opus);
        }
        assert!(!playout.stats().playing);
        assert_eq!(playout.stats().late, 0);
        playout.pull(&mut out, 0);
        assert!(playout.stats().playing);
    }

    /// Runs a sender and an output whose clock is `drift` faster for
    /// `seconds`, with packets arriving in bursts of `burst`. Returns the
    /// stats at the end.
    fn run_clocks(drift: f64, seconds: usize, burst: usize) -> PlayoutStats {
        let packets = tone_packets(seconds * 100);
        let mut playout = Playout::new(TARGET).unwrap();
        let quantum = 256;
        let mut out = vec![0.0; 2 * quantum];
        #[allow(clippy::cast_precision_loss)]
        let pull_interval = quantum as f64 / (f64::from(SAMPLE_RATE) * (1.0 + drift));
        let mut next_pull = 0.0;
        for (n, chunk) in packets.chunks(burst).enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let arrival = (n * burst + burst - 1) as f64 * 0.01;
            while next_pull < arrival {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let played_ns = (next_pull * 1e9) as u64;
                playout.pull(&mut out, played_ns);
                next_pull += pull_interval;
            }
            for (sequence, timestamp, opus) in chunk {
                playout.push(*sequence, *timestamp, opus);
            }
        }
        playout.stats()
    }

    #[test]
    fn clock_drift_moves_the_rate_not_the_delay() {
        for drift in [300e-6, -300e-6] {
            let stats = run_clocks(drift, 60, 1);
            assert_eq!(
                (stats.concealed, stats.underruns, stats.skipped),
                (0, 0, 0),
                "{stats:?}"
            );
            // The output reads 1 / (1 + drift) stream frames per frame.
            assert!(
                (stats.rate * (1.0 + drift) - 1.0).abs() < 50e-6,
                "{stats:?}"
            );
            assert!((stats.level_ms - 30.0).abs() < 10.0, "{stats:?}");
        }
    }

    #[test]
    fn bursts_within_the_target_play_without_gaps() {
        let stats = run_clocks(0.0, 30, 2);
        assert_eq!((stats.concealed, stats.underruns), (0, 0), "{stats:?}");
        // Playback starts the target behind the newest packet, which can
        // skip the first packet of a burst.
        assert!(stats.skipped <= 1, "{stats:?}");
        assert!((stats.level_ms - 30.0).abs() < 10.0, "{stats:?}");
    }

    #[test]
    fn marks_tie_timestamps_to_play_times() {
        let packets = tone_packets(400);
        let mut playout = Playout::new(TARGET).unwrap();
        let mut out = vec![0.0; 2 * 480];
        let mut marks = Vec::new();
        for (n, (sequence, timestamp, opus)) in packets.iter().enumerate() {
            playout.push(*sequence, *timestamp, opus);
            playout.pull(&mut out, n as u64 * 10_000_000);
            if marks.last() != playout.mark().as_ref() {
                marks.extend(playout.mark());
            }
        }
        assert_eq!(marks.len(), 4);
        for pair in marks.windows(2) {
            let elapsed_ns = pair[1].played_ns - pair[0].played_ns;
            let advanced = pair[1].timestamp.wrapping_sub(pair[0].timestamp);
            assert_eq!(elapsed_ns, 1_000_000_000);
            assert!(u64::from(advanced).abs_diff(48_000) < 50, "{advanced}");
        }
    }
}
