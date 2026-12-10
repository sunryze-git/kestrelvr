//! Decoded samples waiting to be played, read at a rate slightly off 1 by
//! windowed-sinc interpolation.

use std::collections::VecDeque;
use std::f64::consts::PI;
use std::sync::LazyLock;

use crate::{CHANNELS, PACKET_FRAMES};

/// Input frames on each side of the read position that one output frame
/// depends on. The reader trails the newest input by this many frames.
const HALF_TAPS: usize = 16;
const TAPS: usize = 2 * HALF_TAPS;

/// Filter phases per input frame. Coefficients between two phases are
/// interpolated.
const PHASES: usize = 256;

/// Cutoff as a fraction of the Nyquist frequency: 21.6 kHz at 48 kHz.
const CUTOFF: f64 = 0.9;

/// Capacity reserved up front so that playing does not allocate, for
/// output quanta up to several thousand frames.
const RESERVED_FRAMES: usize = 16_384;
const RESERVED_BLOCKS: usize = 64;

/// Row `p` holds the taps for a read position `p / PHASES` past an input
/// frame, each row normalized to unit gain at DC.
static FILTER: LazyLock<Vec<[f32; TAPS]>> = LazyLock::new(|| {
    (0..=PHASES)
        .map(|phase| {
            #[allow(clippy::cast_precision_loss)]
            let fraction = phase as f64 / PHASES as f64;
            let mut row = [0.0; TAPS];
            for (tap, coefficient) in row.iter_mut().enumerate() {
                #[allow(clippy::cast_precision_loss)]
                let distance = tap as f64 - (HALF_TAPS - 1) as f64 - fraction;
                *coefficient = windowed_sinc(distance);
            }
            let sum: f64 = row.iter().sum();
            #[allow(clippy::cast_possible_truncation)]
            row.map(|coefficient| (coefficient / sum) as f32)
        })
        .collect()
});

/// The lowpass filter at `distance` input frames from the read position,
/// with a Blackman window over the taps.
fn windowed_sinc(distance: f64) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let x = distance / HALF_TAPS as f64;
    if x.abs() >= 1.0 {
        return 0.0;
    }
    let window = 0.42 + 0.5 * (PI * x).cos() + 0.08 * (2.0 * PI * x).cos();
    let t = PI * CUTOFF * distance;
    let sinc = if t.abs() < 1e-9 { 1.0 } else { t.sin() / t };
    CUTOFF * sinc * window
}

/// Decoded frames and the read position into them.
#[derive(Debug)]
pub struct Resampler {
    /// Interleaved frames. `frames[0]` is frame `base` of everything pushed,
    /// counting the silence the reader starts on.
    frames: VecDeque<[f32; CHANNELS]>,
    base: u64,
    /// Where each pushed block starts and its stream timestamp.
    blocks: VecDeque<(u64, u32)>,
    /// Read position relative to `frames[0]`.
    position: f64,
}

impl Resampler {
    #[must_use]
    pub fn new() -> Self {
        // Build the filter here, not on the first output quantum.
        LazyLock::force(&FILTER);
        let mut resampler = Self {
            frames: VecDeque::with_capacity(RESERVED_FRAMES),
            base: 0,
            blocks: VecDeque::with_capacity(RESERVED_BLOCKS),
            position: 0.0,
        };
        resampler.clear();
        resampler
    }

    /// Drops every frame and starts again on silence, so the first frame
    /// pushed afterwards plays after the filter's left half.
    pub fn clear(&mut self) {
        self.base += self.frames.len() as u64;
        self.frames.clear();
        self.blocks.clear();
        self.frames.resize(HALF_TAPS - 1, [0.0; CHANNELS]);
        #[allow(clippy::cast_precision_loss)]
        let start = (HALF_TAPS - 1) as f64;
        self.position = start;
    }

    /// Appends one decoded packet whose first sample has `timestamp`.
    pub fn push(&mut self, timestamp: u32, samples: &[f32]) {
        debug_assert_eq!(samples.len(), PACKET_FRAMES * CHANNELS);
        self.blocks
            .push_back((self.base + self.frames.len() as u64, timestamp));
        self.frames
            .extend(samples.as_chunks::<CHANNELS>().0.iter().copied());
    }

    /// Timestamp of the last block pushed.
    #[must_use]
    pub fn last_timestamp(&self) -> Option<u32> {
        self.blocks.back().map(|&(_, timestamp)| timestamp)
    }

    /// Frames queued, including those behind the read position that the
    /// filter still reads.
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether no frames are queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Frames ahead of the read position.
    #[must_use]
    pub fn ahead(&self) -> f64 {
        #[allow(clippy::cast_precision_loss)]
        let len = self.frames.len() as f64;
        len - self.position
    }

    /// Frames that must be queued to produce `count` output frames at
    /// `rate`.
    #[must_use]
    pub fn needed(&self, count: usize, rate: f64) -> usize {
        #[allow(clippy::cast_precision_loss)]
        let last = self.position + (count.saturating_sub(1)) as f64 * rate;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let last = last.floor() as usize;
        last + HALF_TAPS + 1
    }

    /// Stream timestamp of the frame at the read position, if it is not
    /// part of the silence the reader started on.
    #[must_use]
    pub fn timestamp(&self) -> Option<u32> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let frame = self.base + self.position.floor() as u64;
        let &(start, timestamp) = self
            .blocks
            .iter()
            .rev()
            .find(|&&(start, _)| start <= frame)?;
        #[allow(clippy::cast_possible_truncation)]
        let offset = (frame - start) as u32;
        Some(timestamp.wrapping_add(offset))
    }

    /// Writes interleaved output frames to `out`, reading `rate` input
    /// frames per output frame, until `out` is full or the input runs out.
    /// Returns the frames written.
    pub fn produce(&mut self, out: &mut [f32], rate: f64) -> usize {
        let mut written = 0;
        for frame in out.as_chunks_mut::<CHANNELS>().0 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let index = self.position.floor() as usize;
            if index + HALF_TAPS >= self.frames.len() {
                break;
            }
            #[allow(clippy::cast_precision_loss)]
            let phase = (self.position - index as f64) * PHASES as f64;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let row = (phase.floor() as usize).min(PHASES - 1);
            #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
            let blend = (phase - row as f64) as f32;
            let (low, high) = (&FILTER[row], &FILTER[row + 1]);
            let first = index + 1 - HALF_TAPS;
            let mut sum = [0.0f32; CHANNELS];
            for tap in 0..TAPS {
                let coefficient = low[tap] + (high[tap] - low[tap]) * blend;
                let input = self.frames[first + tap];
                sum[0] += coefficient * input[0];
                sum[1] += coefficient * input[1];
            }
            frame.copy_from_slice(&sum);
            self.position += rate;
            written += 1;
        }
        self.drop_history();
        written
    }

    /// Drops frames the filter no longer reaches.
    fn drop_history(&mut self) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let index = self.position.floor() as usize;
        let unused = (index + 1).saturating_sub(HALF_TAPS).min(self.frames.len());
        self.frames.drain(..unused);
        self.base += unused as u64;
        #[allow(clippy::cast_precision_loss)]
        let shift = unused as f64;
        self.position -= shift;
        while self.blocks.len() > 1 && self.blocks[1].0 <= self.base {
            self.blocks.pop_front();
        }
    }
}

impl Default for Resampler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SAMPLE_RATE;

    fn sine(frequency: f64, start: usize, count: usize) -> Vec<f32> {
        (start..start + count)
            .flat_map(|n| {
                #[allow(clippy::cast_precision_loss)]
                let phase = 2.0 * PI * frequency * n as f64 / f64::from(SAMPLE_RATE);
                #[allow(clippy::cast_possible_truncation)]
                let value = (0.5 * phase.sin()) as f32;
                [value, -value]
            })
            .collect()
    }

    /// Resamples a tone at `rate` and returns the worst error against the
    /// ideal output, relative to the amplitude.
    fn worst_error(frequency: f64, rate: f64) -> f64 {
        let mut resampler = Resampler::new();
        let mut out = vec![0.0; 2 * 256];
        let mut produced = Vec::new();
        for block in 0..200 {
            resampler.push(
                u32::try_from(block * PACKET_FRAMES).unwrap(),
                &sine(frequency, block * PACKET_FRAMES, PACKET_FRAMES),
            );
            while resampler.needed(256, rate) <= resampler.len() {
                let written = resampler.produce(&mut out, rate);
                produced.extend_from_slice(&out[..2 * written]);
            }
        }
        // Output frame k reads input position k * rate, after the silence
        // the reader starts on.
        let skip = 64;
        produced
            .as_chunks::<2>()
            .0
            .iter()
            .enumerate()
            .skip(skip)
            .map(|(k, frame)| {
                #[allow(clippy::cast_precision_loss)]
                let at = k as f64 * rate;
                let ideal = 0.5 * (2.0 * PI * frequency * at / f64::from(SAMPLE_RATE)).sin();
                assert!((f64::from(frame[0]) + f64::from(frame[1])).abs() < 1e-6);
                (f64::from(frame[0]) - ideal).abs() / 0.5
            })
            .fold(0.0, f64::max)
    }

    #[test]
    fn a_tone_keeps_its_shape_across_rates() {
        for rate in [1.0, 1.000_1, 0.999_7, 1.005, 0.995] {
            for frequency in [100.0, 1000.0, 10_000.0] {
                let error = worst_error(frequency, rate);
                assert!(
                    error < 2e-3,
                    "{frequency} Hz at rate {rate}: worst error {error}"
                );
            }
        }
    }

    #[test]
    fn timestamps_follow_the_read_position() {
        let mut resampler = Resampler::new();
        assert_eq!(resampler.timestamp(), None);
        resampler.push(9600, &sine(440.0, 0, PACKET_FRAMES));
        resampler.push(10_080, &sine(440.0, 480, PACKET_FRAMES));
        assert_eq!(resampler.timestamp(), Some(9600));
        let mut out = vec![0.0; 2 * 500];
        assert_eq!(resampler.produce(&mut out, 1.0), 500);
        assert_eq!(resampler.timestamp(), Some(10_100));
        assert_eq!(resampler.last_timestamp(), Some(10_080));
    }

    #[test]
    fn production_stops_where_the_filter_runs_out_of_input() {
        let mut resampler = Resampler::new();
        resampler.push(0, &sine(440.0, 0, PACKET_FRAMES));
        let mut out = vec![0.0; 2 * 1000];
        assert_eq!(resampler.produce(&mut out, 1.0), PACKET_FRAMES - HALF_TAPS);
        assert_eq!(resampler.produce(&mut out, 1.0), 0);
    }
}
