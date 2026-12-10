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
/// frame, each row normalized to unit gain at DC. Stored as a compact 32 KiB
/// table so all phases stay L1d-resident.
static FILTER: LazyLock<Box<[[f32; TAPS]; PHASES + 1]>> = LazyLock::new(|| {
    let rows: Vec<[f32; TAPS]> = (0..=PHASES)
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
        .collect();
    rows.into_boxed_slice().try_into().expect("PHASES + 1 rows")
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
        const FRAC_BITS: u32 = 32;
        const FRAC_SCALE: f64 = 4_294_967_296.0; // 2^32
        // Match `produce`'s Q32.32 rounding so `needed(count, rate) <= len()`
        // guarantees `produce` writes all `count` frames.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let pos_fp = (self.position * FRAC_SCALE).round() as u64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let step_fp = (rate * FRAC_SCALE).round() as u64;
        #[allow(clippy::cast_possible_truncation)]
        let last = ((pos_fp + (count.saturating_sub(1)) as u64 * step_fp) >> FRAC_BITS) as usize;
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
        const FRAC_BITS: u32 = 32;
        const FRAC_SCALE: f64 = 4_294_967_296.0; // 2^32
        const PHASE_SHIFT: u32 = FRAC_BITS - 8; // PHASES == 256 == 2^8
        const BLEND_MASK: u64 = (1u64 << PHASE_SHIFT) - 1;
        const BLEND_SCALE: f32 = 1.0 / 16_777_216.0; // 2^-24, exact in f32
        const _: () = assert!(PHASES == 256 && PHASE_SHIFT == 24);

        let out_frames = out.as_chunks_mut::<CHANNELS>().0;
        if out_frames.is_empty() {
            return 0;
        }
        let filter = &**FILTER;
        let (front, back) = self.frames.as_slices();
        let front_len = front.len();
        let total_len = front_len + back.len();

        // Step the read position in Q32.32 fixed point (~2.3e-10 frame
        // precision) so the inner loop extracts integer index, filter phase
        // and blend factor with bit shifts instead of libm `floor()` calls.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let mut pos_fp = (self.position * FRAC_SCALE).round() as u64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let step_fp = (rate * FRAC_SCALE).round() as u64;
        let mut written = 0;

        // Fast path when the whole output batch sits inside the contiguous
        // front slice of the ring buffer (the common case, avoiding any
        // wrap-around check inside the sample loop).
        #[allow(clippy::cast_possible_truncation)]
        let last_index = ((pos_fp + (out_frames.len() - 1) as u64 * step_fp) >> FRAC_BITS) as usize;
        if last_index + HALF_TAPS < front_len {
            for frame in out_frames {
                #[allow(clippy::cast_possible_truncation)]
                let index = (pos_fp >> FRAC_BITS) as usize;
                #[allow(clippy::cast_possible_truncation)]
                let row = ((pos_fp >> PHASE_SHIFT) & 0xff) as usize;
                #[allow(clippy::cast_precision_loss)]
                let blend = (pos_fp & BLEND_MASK) as f32 * BLEND_SCALE;
                let first = index + 1 - HALF_TAPS;
                let Some(window) = front
                    .get(first..)
                    .and_then(<[[f32; CHANNELS]]>::first_chunk::<TAPS>)
                else {
                    break;
                };
                let sum = convolve(window, &filter[row], &filter[row + 1], blend);
                frame.copy_from_slice(&sum);
                pos_fp += step_fp;
                written += 1;
            }
        } else {
            for frame in out_frames {
                #[allow(clippy::cast_possible_truncation)]
                let index = (pos_fp >> FRAC_BITS) as usize;
                if index + HALF_TAPS >= total_len {
                    break;
                }
                #[allow(clippy::cast_possible_truncation)]
                let row = ((pos_fp >> PHASE_SHIFT) & 0xff) as usize;
                #[allow(clippy::cast_precision_loss)]
                let blend = (pos_fp & BLEND_MASK) as f32 * BLEND_SCALE;
                let (low, high) = (&filter[row], &filter[row + 1]);
                let first = index + 1 - HALF_TAPS;
                let sum = if let Some(window) = front
                    .get(first..)
                    .and_then(<[[f32; CHANNELS]]>::first_chunk::<TAPS>)
                {
                    convolve(window, low, high, blend)
                } else if let Some(offset) = first.checked_sub(front_len)
                    && let Some(window) = back
                        .get(offset..)
                        .and_then(<[[f32; CHANNELS]]>::first_chunk::<TAPS>)
                {
                    convolve(window, low, high, blend)
                } else {
                    let head = &front[first..];
                    let mut window = [[0.0f32; CHANNELS]; TAPS];
                    window[..head.len()].copy_from_slice(head);
                    window[head.len()..].copy_from_slice(&back[..TAPS - head.len()]);
                    convolve(&window, low, high, blend)
                };
                frame.copy_from_slice(&sum);
                pos_fp += step_fp;
                written += 1;
            }
        }
        #[allow(clippy::cast_precision_loss)]
        {
            self.position += written as f64 * rate;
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

/// Evaluates the 32-tap stereo FIR filter over a contiguous slice using
/// 4-wide interleaved accumulators (two stereo pairs per 128-bit vector,
/// unrolled 2x) so LLVM generates contiguous packed SSE2/NEON loads and ops
/// without deinterleaving or spilling registers.
#[inline]
fn convolve(
    window: &[[f32; CHANNELS]; TAPS],
    low: &[f32; TAPS],
    high: &[f32; TAPS],
    blend: f32,
) -> [f32; CHANNELS] {
    let mut acc0 = [0.0f32; 4];
    let mut acc1 = [0.0f32; 4];
    let (window_chunks, _) = window.as_chunks::<4>();
    let (low_chunks, _) = low.as_chunks::<4>();
    let (high_chunks, _) = high.as_chunks::<4>();
    for ((w, l), h) in window_chunks.iter().zip(low_chunks).zip(high_chunks) {
        let c0 = l[0] + (h[0] - l[0]) * blend;
        let c1 = l[1] + (h[1] - l[1]) * blend;
        let c2 = l[2] + (h[2] - l[2]) * blend;
        let c3 = l[3] + (h[3] - l[3]) * blend;
        let c_lo = [c0, c0, c1, c1];
        let c_hi = [c2, c2, c3, c3];
        let w_lo = [w[0][0], w[0][1], w[1][0], w[1][1]];
        let w_hi = [w[2][0], w[2][1], w[3][0], w[3][1]];
        for lane in 0..4 {
            acc0[lane] += c_lo[lane] * w_lo[lane];
            acc1[lane] += c_hi[lane] * w_hi[lane];
        }
    }
    let sum = [
        acc0[0] + acc1[0],
        acc0[1] + acc1[1],
        acc0[2] + acc1[2],
        acc0[3] + acc1[3],
    ];
    [sum[0] + sum[2], sum[1] + sum[3]]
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

    #[test]
    fn contiguous_and_wrapped_ring_positions_keep_full_accuracy() {
        // Push and produce well past RESERVED_FRAMES (16_384) so the VecDeque
        // wraps around its backing buffer multiple times, exercising front,
        // straddling and back slice paths.
        let rate = 1.000_3;
        let frequency = 1000.0;
        let mut resampler = Resampler::new();
        let mut out = vec![0.0; 2 * 256];
        let mut total_produced = 0usize;
        let mut saw_wrapped = false;
        let mut worst = 0.0f64;
        for block in 0..80 {
            resampler.push(
                u32::try_from(block * PACKET_FRAMES).expect("fits u32"),
                &sine(frequency, block * PACKET_FRAMES, PACKET_FRAMES),
            );
            while resampler.needed(256, rate) <= resampler.len() {
                if !resampler.frames.as_slices().1.is_empty() {
                    saw_wrapped = true;
                }
                let written = resampler.produce(&mut out, rate);
                assert_eq!(written, 256);
                for (i, frame) in out.as_chunks::<2>().0.iter().enumerate() {
                    let k = total_produced + i;
                    if k >= 64 {
                        #[allow(clippy::cast_precision_loss)]
                        let at = k as f64 * rate;
                        let ideal =
                            0.5 * (2.0 * PI * frequency * at / f64::from(SAMPLE_RATE)).sin();
                        assert!((f64::from(frame[0]) + f64::from(frame[1])).abs() < 1e-6);
                        worst = worst.max((f64::from(frame[0]) - ideal).abs() / 0.5);
                    }
                }
                total_produced += written;
            }
        }
        assert!(saw_wrapped, "ring buffer never wrapped during test");
        assert!(worst < 2e-3, "worst wrapped error {worst}");
    }

    #[test]
    fn needed_matches_q32_32_boundary_rounding() {
        let mut resampler = Resampler::new();
        resampler.push(0, &sine(440.0, 0, PACKET_FRAMES));
        let rate = 1.0 - 1e-10;
        let count = PACKET_FRAMES - HALF_TAPS + 1;
        let mut out = vec![0.0; 2 * count];
        if resampler.needed(count, rate) <= resampler.len() {
            assert_eq!(resampler.produce(&mut out, rate), count);
        } else {
            assert_eq!(resampler.needed(count - 1, rate), resampler.len());
            assert_eq!(
                resampler.produce(&mut out[..2 * (count - 1)], rate),
                count - 1
            );
        }
    }
}
