//! Head pose history and prediction for Monado's pose queries.

use std::collections::VecDeque;

use glam::{Quat, Vec3};
use kestrel_proto::Pose;

/// Samples kept. The headset sends one per frame or more often, so this
/// covers at least the last 100 ms at 120 Hz.
const HISTORY: usize = 16;

/// Furthest a pose is extrapolated past the newest sample.
const MAX_EXTRAPOLATION_NS: i64 = 50_000_000;

/// Eye height above the stage origin of the head before the headset sends a
/// pose. `server/monado/instance.cpp` uses the same value for the LOCAL space
/// offset.
const STANDING_EYE_HEIGHT_M: f32 = 1.6;

/// Head before the first sample: upright at standing height, facing -Z.
pub const STATIONARY: Pose = Pose {
    orientation: [0.0, 0.0, 0.0, 1.0],
    position: [0.0, STANDING_EYE_HEIGHT_M, 0.0],
};

/// Recent head poses on the server's monotonic clock.
#[derive(Debug, Default)]
pub struct PoseHistory {
    /// Oldest first, strictly increasing in time.
    samples: VecDeque<Sample>,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    time_ns: i64,
    orientation: Quat,
    position: Vec3,
}

impl PoseHistory {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            samples: VecDeque::new(),
        }
    }

    /// Adds a pose sampled at `time_ns`. Samples older than the newest one,
    /// which UDP reordering produces, are dropped. Returns whether the
    /// sample was added.
    pub fn push(&mut self, time_ns: i64, pose: &Pose) -> bool {
        if self
            .samples
            .back()
            .is_some_and(|newest| newest.time_ns >= time_ns)
        {
            return false;
        }
        if self.samples.len() == HISTORY {
            self.samples.pop_front();
        }
        self.samples.push_back(Sample {
            time_ns,
            orientation: Quat::from_array(pose.orientation).normalize(),
            position: Vec3::from_array(pose.position),
        });
        true
    }

    /// The pose at `at_ns`: interpolated between samples within the history,
    /// extrapolated from the two newest after it, for at most 50 ms.
    #[must_use]
    pub fn predict(&self, at_ns: i64) -> Pose {
        let (Some(oldest), Some(newest)) = (self.samples.front(), self.samples.back()) else {
            return STATIONARY;
        };
        if at_ns <= oldest.time_ns {
            return oldest.pose();
        }
        if at_ns >= newest.time_ns {
            return self.extrapolate(at_ns);
        }
        let after = self
            .samples
            .partition_point(|sample| sample.time_ns <= at_ns);
        let (a, b) = (&self.samples[after - 1], &self.samples[after]);
        a.towards(b, fraction(at_ns - a.time_ns, b.time_ns - a.time_ns))
    }

    fn extrapolate(&self, at_ns: i64) -> Pose {
        let count = self.samples.len();
        let newest = &self.samples[count - 1];
        if count < 2 {
            return newest.pose();
        }
        let previous = &self.samples[count - 2];
        let ahead_ns = (at_ns - newest.time_ns).min(MAX_EXTRAPOLATION_NS);
        // A fraction of 1 is the newest sample, 2 is one more interval along.
        previous.towards(
            newest,
            1.0 + fraction(ahead_ns, newest.time_ns - previous.time_ns),
        )
    }
}

impl Sample {
    fn pose(&self) -> Pose {
        Pose {
            orientation: self.orientation.to_array(),
            position: self.position.to_array(),
        }
    }

    /// Moves from this sample towards `to` at constant linear and angular
    /// velocity; `t` is 0 here and 1 at `to`, and may be larger.
    fn towards(&self, to: &Self, t: f32) -> Pose {
        let mut delta = to.orientation * self.orientation.inverse();
        // q and -q are the same rotation; take the short way round.
        if delta.w < 0.0 {
            delta = -delta;
        }
        let orientation = Quat::from_scaled_axis(delta.to_scaled_axis() * t) * self.orientation;
        Pose {
            orientation: orientation.normalize().to_array(),
            position: self.position.lerp(to.position, t).to_array(),
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "time spans of a few hundred milliseconds fit an f32 fraction"
)]
fn fraction(part_ns: i64, whole_ns: i64) -> f32 {
    part_ns as f32 / whole_ns as f32
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_PI_2;

    use super::*;

    const MS: i64 = 1_000_000;

    fn pose(yaw: f32, position: [f32; 3]) -> Pose {
        Pose {
            orientation: Quat::from_rotation_y(yaw).to_array(),
            position,
        }
    }

    fn assert_close(actual: &Pose, expected: &Pose) {
        let same_rotation = Quat::from_array(actual.orientation)
            .angle_between(Quat::from_array(expected.orientation))
            < 1e-4;
        let same_position =
            Vec3::from_array(actual.position).distance(Vec3::from_array(expected.position)) < 1e-5;
        assert!(same_rotation && same_position, "{actual:?} != {expected:?}");
    }

    #[test]
    fn head_is_stationary_at_standing_height_before_any_sample() {
        let history = PoseHistory::new();
        assert_eq!(history.predict(0), STATIONARY);
        assert_eq!(history.predict(1_000 * MS), STATIONARY);
    }

    #[test]
    fn single_sample_is_held() {
        let mut history = PoseHistory::new();
        let sample = pose(0.3, [0.1, 1.7, 0.2]);
        history.push(100 * MS, &sample);
        assert_close(&history.predict(50 * MS), &sample);
        assert_close(&history.predict(130 * MS), &sample);
    }

    #[test]
    fn extrapolates_linear_and_angular_velocity() {
        let mut history = PoseHistory::new();
        // 1 m/s along x and a quarter turn per second about y.
        history.push(0, &pose(0.0, [0.0, 1.6, 0.0]));
        history.push(10 * MS, &pose(FRAC_PI_2 * 0.01, [0.01, 1.6, 0.0]));
        assert_close(
            &history.predict(30 * MS),
            &pose(FRAC_PI_2 * 0.03, [0.03, 1.6, 0.0]),
        );
    }

    #[test]
    fn extrapolation_stops_at_50_ms() {
        let mut history = PoseHistory::new();
        history.push(0, &pose(0.0, [0.0, 1.6, 0.0]));
        history.push(10 * MS, &pose(FRAC_PI_2 * 0.01, [0.01, 1.6, 0.0]));
        let capped = pose(FRAC_PI_2 * 0.06, [0.06, 1.6, 0.0]);
        assert_close(&history.predict(60 * MS), &capped);
        assert_close(&history.predict(500 * MS), &capped);
    }

    #[test]
    fn rotation_takes_the_short_way_across_the_quaternion_sign_flip() {
        let mut history = PoseHistory::new();
        let first = pose(0.0, [0.0; 3]);
        // The same small rotation, stored as -q.
        let flipped = Quat::from_rotation_y(0.02);
        history.push(0, &first);
        history.push(
            10 * MS,
            &Pose {
                orientation: (-flipped).to_array(),
                position: [0.0; 3],
            },
        );
        assert_close(&history.predict(20 * MS), &pose(0.04, [0.0; 3]));
    }

    #[test]
    fn interpolates_between_samples_and_holds_the_oldest() {
        let mut history = PoseHistory::new();
        history.push(0, &pose(0.0, [0.0, 1.6, 0.0]));
        history.push(10 * MS, &pose(0.2, [0.2, 1.6, 0.0]));
        history.push(20 * MS, &pose(0.2, [0.2, 1.6, 0.4]));
        assert_close(&history.predict(5 * MS), &pose(0.1, [0.1, 1.6, 0.0]));
        assert_close(&history.predict(15 * MS), &pose(0.2, [0.2, 1.6, 0.2]));
        assert_close(&history.predict(-5 * MS), &pose(0.0, [0.0, 1.6, 0.0]));
    }

    #[test]
    fn late_samples_are_dropped_and_old_ones_expire() {
        let mut history = PoseHistory::new();
        assert!(history.push(10 * MS, &pose(0.0, [1.0, 0.0, 0.0])));
        assert!(!history.push(5 * MS, &pose(0.0, [9.0, 0.0, 0.0])));
        assert!(!history.push(10 * MS, &pose(0.0, [9.0, 0.0, 0.0])));
        assert_close(&history.predict(10 * MS), &pose(0.0, [1.0, 0.0, 0.0]));

        for n in 0..=HISTORY {
            let n = i64::try_from(n).expect("small");
            history.push((20 + n) * MS, &pose(0.0, [0.0; 3]));
        }
        assert_eq!(history.samples.len(), HISTORY);
        assert_eq!(history.samples[0].time_ns, 21 * MS);
    }
}
