//! Where the band of each frame's warp looks: the headset's tracked gaze,
//! filtered and predicted to the frame's display time, or the fixed gaze
//! the headset chose while no tracked gaze comes.

use std::f32::consts::FRAC_PI_2;

/// Time constant of the low-pass filter on the gaze angles. WiVRn filters
/// gaze over 30 ms (research.md): enough to quiet tracker noise and
/// fixational eye movements, short against the band, which reaches about
/// 20 degrees to each side of the center.
const FILTER_NS: f32 = 30_000_000.0;

/// A gaze older than this at a frame's display time no longer moves the
/// band. It covers a blink, during which trackers report no gaze.
pub const STALE_NS: i64 = 200_000_000;

/// Time constant of the move between the tracked and the fixed gaze when
/// one takes over from the other.
const BLEND_NS: f32 = 150_000_000.0;

/// Furthest a gaze is predicted past its sample.
const MAX_PREDICTION_NS: i64 = 50_000_000;

/// The fastest rate the prediction follows, in rad/s: about the top of
/// smooth pursuit. A saccade is faster and cannot be predicted, since it
/// lands within tens of milliseconds wherever it was aimed.
const MAX_PREDICTED_RATE: f32 = 0.7;

/// The gaze of the frames: angles right and up from straight ahead in the
/// head's view space, in radians, like `GazeOffset`.
#[derive(Debug, Default)]
pub struct GazeFilter {
    tracked: Option<Tracked>,
    /// How far the frames follow the tracked gaze rather than the fixed
    /// one, 0 to 1, at `weight_at_ns`.
    weight: f32,
    weight_at_ns: i64,
    /// The latest frame's display time and gaze. Each eye's encoder asks
    /// separately, and a sample can arrive between the two.
    frame: Option<(i64, FrameGaze)>,
}

#[derive(Debug, Clone, Copy)]
struct Tracked {
    angles: [f32; 2],
    /// In rad/s.
    rate: [f32; 2],
    /// The server time of the newest sample.
    at_ns: i64,
}

/// Where a frame's band looks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameGaze {
    /// Right and up from straight ahead, in radians.
    pub angles: [f32; 2],
    /// The tracked gaze has the larger part in `angles`.
    pub follows_eyes: bool,
}

impl GazeFilter {
    /// Takes a tracked gaze `direction` (view space, -Z ahead) sampled at
    /// server time `at_ns`. Samples older than the newest are dropped.
    pub fn push(&mut self, at_ns: i64, direction: [f32; 3]) {
        let sample = angles_of(direction);
        match &mut self.tracked {
            Some(tracked) if at_ns <= tracked.at_ns => {}
            Some(tracked) if at_ns - tracked.at_ns <= STALE_NS => {
                #[expect(clippy::cast_precision_loss, reason = "under 200 ms in ns")]
                let elapsed_ns = (at_ns - tracked.at_ns) as f32;
                let alpha = 1.0 - (-elapsed_ns / FILTER_NS).exp();
                for axis in 0..2 {
                    let moved = alpha * (sample[axis] - tracked.angles[axis]);
                    tracked.angles[axis] += moved;
                    let rate = moved / (elapsed_ns / 1e9);
                    tracked.rate[axis] += alpha * (rate - tracked.rate[axis]);
                }
                tracked.at_ns = at_ns;
            }
            _ => {
                self.tracked = Some(Tracked {
                    angles: sample,
                    rate: [0.0; 2],
                    at_ns,
                });
            }
        }
    }

    /// Where the band of a frame displayed at server time `at_ns` looks,
    /// with `fixed` the fixed gaze. A frame for the same time as the last
    /// gets the same gaze, and one for an earlier time leaves the blend
    /// between the two where it is.
    pub fn at(&mut self, at_ns: i64, fixed: [f32; 2]) -> FrameGaze {
        if let Some((frame_ns, gaze)) = self.frame
            && frame_ns == at_ns
        {
            return gaze;
        }
        let fresh = self
            .tracked
            .filter(|tracked| at_ns - tracked.at_ns <= STALE_NS);
        if at_ns > self.weight_at_ns {
            #[expect(clippy::cast_precision_loss, reason = "the blend settles in seconds")]
            let elapsed_ns = (at_ns - self.weight_at_ns).min(i64::from(i32::MAX)) as f32;
            let target = if fresh.is_some() { 1.0 } else { 0.0 };
            self.weight += (target - self.weight) * (1.0 - (-elapsed_ns / BLEND_NS).exp());
            self.weight_at_ns = at_ns;
        }
        let tracked = self
            .tracked
            .map_or(fixed, |tracked| tracked.predicted(at_ns));
        let gaze = FrameGaze {
            angles: [0, 1].map(|axis| fixed[axis] + self.weight * (tracked[axis] - fixed[axis])),
            follows_eyes: self.weight > 0.5,
        };
        self.frame = Some((at_ns, gaze));
        gaze
    }
}

impl Tracked {
    /// The angles at `at_ns`, moved on at the filtered rate held to
    /// [`MAX_PREDICTED_RATE`] for at most [`MAX_PREDICTION_NS`].
    fn predicted(&self, at_ns: i64) -> [f32; 2] {
        #[expect(clippy::cast_precision_loss, reason = "at most 50 ms in ns")]
        let ahead_s = (at_ns - self.at_ns).clamp(0, MAX_PREDICTION_NS) as f32 / 1e9;
        let speed = self.rate[0].hypot(self.rate[1]);
        let held = if speed > MAX_PREDICTED_RATE {
            MAX_PREDICTED_RATE / speed
        } else {
            1.0
        };
        [0, 1].map(|axis| self.angles[axis] + self.rate[axis] * held * ahead_s)
    }
}

/// The angles right and up of `direction`, -Z ahead.
pub fn angles_of(direction: [f32; 3]) -> [f32; 2] {
    let [x, y, z] = direction;
    [x.atan2(-z), y.atan2(x.hypot(z))]
}

/// The unit direction `angles` right and up point along, -Z ahead.
pub fn direction_of(angles: [f32; 2]) -> [f32; 3] {
    let [right, up] = angles.map(|angle| angle.clamp(-FRAC_PI_2, FRAC_PI_2));
    [right.sin() * up.cos(), up.sin(), -right.cos() * up.cos()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    fn close(actual: [f32; 2], expected: [f32; 2], tolerance: f32) -> bool {
        (0..2).all(|axis| (actual[axis] - expected[axis]).abs() <= tolerance)
    }

    #[test]
    fn angles_and_directions_convert_both_ways() {
        let angles = [0.3, -0.2];
        let direction = direction_of(angles);
        assert!(close(angles_of(direction), angles, 1e-6));
        assert!(close(angles_of([0.0, 0.0, -1.0]), [0.0, 0.0], 1e-6));
        let length = direction.iter().map(|value| value * value).sum::<f32>();
        assert!((length - 1.0).abs() < 1e-6);
    }

    #[test]
    fn without_a_gaze_the_frames_hold_the_fixed_gaze() {
        let mut filter = GazeFilter::default();
        let fixed = [0.0, -0.1];
        let gaze = filter.at(100 * MS, fixed);
        assert_eq!(gaze.angles, fixed);
        assert!(!gaze.follows_eyes);
    }

    #[test]
    fn a_steady_gaze_takes_over_smoothly_and_is_filtered() {
        let mut filter = GazeFilter::default();
        let looked = [0.2, 0.1];
        let direction = direction_of(looked);
        // Frames are displayed 40 ms after the gaze sampled with them.
        let mut previous = filter.at(40 * MS, [0.0; 2]).angles;
        let mut largest_step = 0.0f32;
        for frame in 1..=90 {
            let at = frame * 11 * MS;
            filter.push(at, direction);
            let angles = filter.at(at + 40 * MS, [0.0; 2]).angles;
            largest_step = largest_step.max((angles[0] - previous[0]).abs());
            previous = angles;
        }
        assert!(close(previous, looked, 1e-3), "{previous:?}");
        // 0.2 rad reached over about 150 ms, never in one jump.
        assert!(largest_step < 0.03, "{largest_step}");
        assert!(filter.at(991 * MS, [0.0; 2]).follows_eyes);

        // Tracker noise of 0.02 rad moves the filtered gaze far less.
        let mut filter = GazeFilter::default();
        for sample in 0..200 {
            let noise = if sample % 2 == 0 { 0.02 } else { -0.02 };
            filter.push(sample * 11 * MS, direction_of([noise, 0.0]));
        }
        let angles = filter.at(2200 * MS, [0.0; 2]).angles;
        assert!(angles[0].abs() < 0.01, "{angles:?}");
    }

    #[test]
    fn a_stale_gaze_falls_back_to_the_fixed_gaze_smoothly() {
        let mut filter = GazeFilter::default();
        let fixed = [0.0, -0.05];
        for sample in 0..180 {
            filter.push(sample * 11 * MS, direction_of([0.25, 0.0]));
            filter.at(sample * 11 * MS, fixed);
        }
        let last = 179 * 11 * MS;
        let mut previous = filter.at(last, fixed);
        assert!(previous.follows_eyes);
        // Within STALE_NS the band stays on the last gaze.
        let held = filter.at(last + STALE_NS - MS, fixed);
        assert!(close(held.angles, previous.angles, 1e-3));
        previous = held;
        let mut largest_step = 0.0f32;
        for frame in 1..100 {
            let gaze = filter.at(last + STALE_NS + frame * 11 * MS, fixed);
            largest_step = largest_step.max((gaze.angles[0] - previous.angles[0]).abs());
            previous = gaze;
        }
        assert!(close(previous.angles, fixed, 1e-3), "{previous:?}");
        assert!(!previous.follows_eyes);
        assert!(largest_step < 0.03, "{largest_step}");
    }

    #[test]
    fn both_eyes_of_a_frame_get_the_same_gaze() {
        let mut filter = GazeFilter::default();
        filter.push(0, direction_of([0.1, 0.0]));
        let left = filter.at(30 * MS, [0.0; 2]);
        filter.push(11 * MS, direction_of([0.2, 0.0]));
        let right = filter.at(30 * MS, [0.0; 2]);
        assert_eq!(left, right);
    }

    #[test]
    fn pursuit_is_predicted_and_a_saccade_is_not_followed_past_its_rate() {
        // Smooth pursuit at 0.3 rad/s.
        let mut filter = GazeFilter::default();
        for sample in 0..60 {
            #[expect(clippy::cast_precision_loss, reason = "small sample counts")]
            let angle = 0.3 * (sample * 11) as f32 / 1000.0;
            filter.push(sample * 11 * MS, direction_of([angle, 0.0]));
        }
        let last = 59 * 11 * MS;
        let sampled = 0.3 * 0.649;
        let ahead = filter.at(last + 40 * MS, [0.0; 2]).angles[0];
        // The filter trails by about its time constant, and the prediction
        // makes most of that up.
        assert!(ahead > sampled - 0.003, "{ahead} against {sampled}");

        // A jump of 0.4 rad between two samples predicts at most
        // MAX_PREDICTED_RATE for at most MAX_PREDICTION_NS past the filter.
        let mut filter = GazeFilter::default();
        filter.push(0, direction_of([0.0, 0.0]));
        filter.push(11 * MS, direction_of([0.4, 0.0]));
        let tracked = filter.tracked.unwrap();
        let far = filter.at(11 * MS + STALE_NS, [0.0; 2]).angles[0];
        let limit = tracked.angles[0] + MAX_PREDICTED_RATE * 0.05;
        assert!(far <= limit + 1e-4, "{far} > {limit}");
    }
}
