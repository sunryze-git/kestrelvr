//! Pose history and prediction for Monado's pose queries.

use glam::{Quat, Vec3};
use kestrel_proto::{Pose, PoseFlags, Velocity};

/// Samples kept. The headset sends one per frame or more often, so this
/// covers at least the last 100 ms at 120 Hz.
const HISTORY: usize = 16;
const _: () = assert!(HISTORY.is_power_of_two());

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

/// A pose and the velocities the headset reported with it, in the tracking
/// space (protocol.md section 6).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Motion {
    pub pose: Pose,
    /// In m/s.
    pub linear_velocity: Option<[f32; 3]>,
    /// The rotation axis scaled by the rate in rad/s.
    pub angular_velocity: Option<[f32; 3]>,
}

impl Motion {
    /// A pose without velocities.
    #[must_use]
    pub const fn still(pose: Pose) -> Self {
        Self {
            pose,
            linear_velocity: None,
            angular_velocity: None,
        }
    }

    /// `pose` with the parts of `velocity` that `flags` mark valid and that
    /// are finite.
    #[must_use]
    pub fn reported(pose: Pose, velocity: &Velocity, flags: PoseFlags) -> Self {
        let valid = |flag, vector: [f32; 3]| {
            (flags.contains(flag) && vector.iter().all(|value| value.is_finite())).then_some(vector)
        };
        Self {
            pose,
            linear_velocity: valid(PoseFlags::LINEAR_VELOCITY_VALID, velocity.linear),
            angular_velocity: valid(PoseFlags::ANGULAR_VELOCITY_VALID, velocity.angular),
        }
    }
}

/// Recent poses of one tracked point on the server's monotonic clock.
#[derive(Debug)]
pub struct PoseHistory {
    /// Ring buffer of recent samples, oldest at `head`, strictly increasing in
    /// time.
    samples: [Sample; HISTORY],
    head: usize,
    len: usize,
}

impl Default for PoseHistory {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    time_ns: i64,
    orientation: Quat,
    position: Vec3,
    linear_velocity: Option<Vec3>,
    angular_velocity: Option<Vec3>,
}

impl Sample {
    const ZERO: Self = Self {
        time_ns: 0,
        orientation: Quat::IDENTITY,
        position: Vec3::ZERO,
        linear_velocity: None,
        angular_velocity: None,
    };
}

impl PoseHistory {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            samples: [Sample::ZERO; HISTORY],
            head: 0,
            len: 0,
        }
    }

    #[inline]
    fn slot(&self, index: usize) -> usize {
        (self.head + index) & (HISTORY - 1)
    }

    #[inline]
    fn get(&self, index: usize) -> &Sample {
        &self.samples[self.slot(index)]
    }

    /// Adds a pose sampled at `time_ns`. Samples older than the newest one,
    /// which UDP reordering produces, are dropped. Returns whether the
    /// sample was added.
    pub fn push(&mut self, time_ns: i64, motion: &Motion) -> bool {
        if self.len > 0 && self.get(self.len - 1).time_ns >= time_ns {
            return false;
        }
        let pose = &motion.pose;
        let sample = Sample {
            time_ns,
            orientation: Quat::from_array(pose.orientation).normalize(),
            position: Vec3::from_array(pose.position),
            linear_velocity: motion.linear_velocity.map(Vec3::from_array),
            angular_velocity: motion.angular_velocity.map(Vec3::from_array),
        };
        if self.len == HISTORY {
            self.samples[self.head] = sample;
            self.head = (self.head + 1) & (HISTORY - 1);
        } else {
            let slot = self.slot(self.len);
            self.samples[slot] = sample;
            self.len += 1;
        }
        true
    }

    /// The pose at `at_ns` and the velocities the headset reported around
    /// it. Within the history, poses and velocities are interpolated between
    /// samples. After it, the newest sample is extrapolated for at most
    /// 50 ms with its velocities; a velocity the headset did not report is
    /// estimated from the two newest samples.
    #[must_use]
    pub fn predict(&self, at_ns: i64) -> Motion {
        if self.len == 0 {
            return Motion::still(STATIONARY);
        }
        let oldest = self.get(0);
        if at_ns <= oldest.time_ns {
            return oldest.motion();
        }
        let newest = self.get(self.len - 1);
        if at_ns >= newest.time_ns {
            return self.extrapolate(at_ns);
        }
        let mut lo = 1;
        let mut hi = self.len - 1;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get(mid).time_ns <= at_ns {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let (a, b) = (self.get(lo - 1), self.get(lo));
        let t = fraction(at_ns - a.time_ns, b.time_ns - a.time_ns);
        let lerp = |from: Option<Vec3>, to: Option<Vec3>| {
            from.zip(to).map(|(from, to)| from.lerp(to, t).to_array())
        };
        Motion {
            pose: a.towards(b, t),
            linear_velocity: lerp(a.linear_velocity, b.linear_velocity),
            angular_velocity: lerp(a.angular_velocity, b.angular_velocity),
        }
    }

    fn extrapolate(&self, at_ns: i64) -> Motion {
        let newest = self.get(self.len - 1);
        let ahead_ns = (at_ns - newest.time_ns).min(MAX_EXTRAPOLATION_NS);
        // Only fall back to the previous sample when a reported velocity is
        // missing. A fraction of 1 is the newest sample, 2 is one more interval along.
        let (position, orientation) = match (newest.linear_velocity, newest.angular_velocity) {
            (Some(linear), Some(angular)) => {
                let seconds = fraction(ahead_ns, 1_000_000_000);
                (
                    (newest.position + linear * seconds).to_array(),
                    (Quat::from_scaled_axis(angular * seconds) * newest.orientation)
                        .normalize()
                        .to_array(),
                )
            }
            (None, None) => {
                if self.len >= 2 {
                    let previous = self.get(self.len - 2);
                    let pose = previous.towards(
                        newest,
                        1.0 + fraction(ahead_ns, newest.time_ns - previous.time_ns),
                    );
                    (pose.position, pose.orientation)
                } else {
                    (newest.position.to_array(), newest.orientation.to_array())
                }
            }
            (Some(linear), None) => {
                let seconds = fraction(ahead_ns, 1_000_000_000);
                let orientation = if self.len >= 2 {
                    let previous = self.get(self.len - 2);
                    let t = 1.0 + fraction(ahead_ns, newest.time_ns - previous.time_ns);
                    previous.orientation_towards(newest, t)
                } else {
                    newest.orientation.to_array()
                };
                ((newest.position + linear * seconds).to_array(), orientation)
            }
            (None, Some(angular)) => {
                let seconds = fraction(ahead_ns, 1_000_000_000);
                let position = if self.len >= 2 {
                    let previous = self.get(self.len - 2);
                    let t = 1.0 + fraction(ahead_ns, newest.time_ns - previous.time_ns);
                    previous.position.lerp(newest.position, t).to_array()
                } else {
                    newest.position.to_array()
                };
                (
                    position,
                    (Quat::from_scaled_axis(angular * seconds) * newest.orientation)
                        .normalize()
                        .to_array(),
                )
            }
        };
        Motion {
            pose: Pose {
                orientation,
                position,
            },
            ..newest.motion()
        }
    }
}

impl Sample {
    fn motion(&self) -> Motion {
        Motion {
            pose: Pose {
                orientation: self.orientation.to_array(),
                position: self.position.to_array(),
            },
            linear_velocity: self.linear_velocity.map(|velocity| velocity.to_array()),
            angular_velocity: self.angular_velocity.map(|velocity| velocity.to_array()),
        }
    }

    /// Rotates from this sample towards `to` at constant angular velocity;
    /// `t` is 0 here and 1 at `to`, and may be larger.
    fn orientation_towards(&self, to: &Self, t: f32) -> [f32; 4] {
        let mut delta = to.orientation * self.orientation.inverse();
        // q and -q are the same rotation; take the short way round.
        if delta.w < 0.0 {
            delta = -delta;
        }
        (Quat::from_scaled_axis(delta.to_scaled_axis() * t) * self.orientation)
            .normalize()
            .to_array()
    }

    /// Moves from this sample towards `to` at constant linear and angular
    /// velocity; `t` is 0 here and 1 at `to`, and may be larger.
    fn towards(&self, to: &Self, t: f32) -> Pose {
        Pose {
            orientation: self.orientation_towards(to, t),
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

    fn moving(pose: Pose, linear: [f32; 3], angular: [f32; 3]) -> Motion {
        Motion {
            pose,
            linear_velocity: Some(linear),
            angular_velocity: Some(angular),
        }
    }

    /// Uniform in -1 to 1, from a fixed seed so the test is repeatable.
    struct Noise(u64);

    impl Noise {
        #[expect(clippy::cast_precision_loss, reason = "53 bits fit an f64 exactly")]
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            #[expect(clippy::cast_possible_truncation, reason = "a value in -1 to 1")]
            let value = ((self.0 >> 11) as f64 / (1_u64 << 53) as f64 * 2.0 - 1.0) as f32;
            value
        }
    }

    #[test]
    fn head_is_stationary_at_standing_height_before_any_sample() {
        let history = PoseHistory::new();
        assert_eq!(history.predict(0), Motion::still(STATIONARY));
        assert_eq!(history.predict(1_000 * MS).pose, STATIONARY);
    }

    #[test]
    fn single_sample_is_held() {
        let mut history = PoseHistory::new();
        let sample = pose(0.3, [0.1, 1.7, 0.2]);
        history.push(100 * MS, &Motion::still(sample));
        assert_close(&history.predict(50 * MS).pose, &sample);
        assert_close(&history.predict(130 * MS).pose, &sample);
    }

    #[test]
    fn extrapolates_linear_and_angular_velocity() {
        let mut history = PoseHistory::new();
        // 1 m/s along x and a quarter turn per second about y.
        history.push(0, &Motion::still(pose(0.0, [0.0, 1.6, 0.0])));
        history.push(
            10 * MS,
            &Motion::still(pose(FRAC_PI_2 * 0.01, [0.01, 1.6, 0.0])),
        );
        assert_close(
            &history.predict(30 * MS).pose,
            &pose(FRAC_PI_2 * 0.03, [0.03, 1.6, 0.0]),
        );
    }

    #[test]
    fn extrapolation_stops_at_50_ms() {
        let mut history = PoseHistory::new();
        history.push(0, &Motion::still(pose(0.0, [0.0, 1.6, 0.0])));
        history.push(
            10 * MS,
            &Motion::still(pose(FRAC_PI_2 * 0.01, [0.01, 1.6, 0.0])),
        );
        let capped = pose(FRAC_PI_2 * 0.06, [0.06, 1.6, 0.0]);
        assert_close(&history.predict(60 * MS).pose, &capped);
        assert_close(&history.predict(500 * MS).pose, &capped);
    }

    #[test]
    fn rotation_takes_the_short_way_across_the_quaternion_sign_flip() {
        let mut history = PoseHistory::new();
        let first = pose(0.0, [0.0; 3]);
        // The same small rotation, stored as -q.
        let flipped = Quat::from_rotation_y(0.02);
        history.push(0, &Motion::still(first));
        history.push(
            10 * MS,
            &Motion::still(Pose {
                orientation: (-flipped).to_array(),
                position: [0.0; 3],
            }),
        );
        assert_close(&history.predict(20 * MS).pose, &pose(0.04, [0.0; 3]));
    }

    #[test]
    fn interpolates_between_samples_and_holds_the_oldest() {
        let mut history = PoseHistory::new();
        history.push(0, &Motion::still(pose(0.0, [0.0, 1.6, 0.0])));
        history.push(10 * MS, &Motion::still(pose(0.2, [0.2, 1.6, 0.0])));
        history.push(20 * MS, &Motion::still(pose(0.2, [0.2, 1.6, 0.4])));
        assert_close(&history.predict(5 * MS).pose, &pose(0.1, [0.1, 1.6, 0.0]));
        assert_close(&history.predict(15 * MS).pose, &pose(0.2, [0.2, 1.6, 0.2]));
        assert_close(&history.predict(-5 * MS).pose, &pose(0.0, [0.0, 1.6, 0.0]));
    }

    #[test]
    fn a_single_sample_extrapolates_with_its_velocities() {
        let mut history = PoseHistory::new();
        // 1 m/s along x and a quarter turn per second about y.
        let sample = moving(
            pose(0.0, [0.0, 1.6, 0.0]),
            [1.0, 0.0, 0.0],
            [0.0, FRAC_PI_2, 0.0],
        );
        history.push(0, &sample);
        let predicted = history.predict(20 * MS);
        assert_close(&predicted.pose, &pose(FRAC_PI_2 * 0.02, [0.02, 1.6, 0.0]));
        assert_eq!(predicted.linear_velocity, sample.linear_velocity);
        assert_eq!(predicted.angular_velocity, sample.angular_velocity);
        assert_close(
            &history.predict(500 * MS).pose,
            &pose(FRAC_PI_2 * 0.05, [0.05, 1.6, 0.0]),
        );
    }

    #[test]
    fn a_missing_velocity_falls_back_to_the_two_newest_samples() {
        let mut history = PoseHistory::new();
        // The samples turn at a quarter turn per second and stand still; the
        // headset reports a linear velocity of 1 m/s along z but no angular
        // velocity.
        let still = |yaw| Motion {
            pose: pose(yaw, [0.0, 1.6, 0.0]),
            linear_velocity: Some([0.0, 0.0, 1.0]),
            angular_velocity: None,
        };
        history.push(0, &still(0.0));
        history.push(10 * MS, &still(FRAC_PI_2 * 0.01));
        let predicted = history.predict(30 * MS);
        assert_close(&predicted.pose, &pose(FRAC_PI_2 * 0.03, [0.0, 1.6, 0.02]));
        assert_eq!(predicted.angular_velocity, None);
    }

    #[test]
    fn velocities_are_interpolated_between_samples() {
        let mut history = PoseHistory::new();
        history.push(0, &moving(pose(0.0, [0.0; 3]), [0.0; 3], [0.0; 3]));
        history.push(
            10 * MS,
            &moving(pose(0.0, [0.0; 3]), [1.0, 0.0, 0.0], [0.0, 2.0, 0.0]),
        );
        history.push(20 * MS, &Motion::still(pose(0.0, [0.0; 3])));
        let between = history.predict(5 * MS);
        assert_eq!(between.linear_velocity, Some([0.5, 0.0, 0.0]));
        assert_eq!(between.angular_velocity, Some([0.0, 1.0, 0.0]));
        assert_eq!(history.predict(15 * MS).linear_velocity, None);
    }

    #[test]
    fn only_valid_finite_velocities_are_kept() {
        let velocity = Velocity {
            linear: [1.0, f32::NAN, 0.0],
            angular: [0.0, 1.0, 0.0],
        };
        let all = PoseFlags::LINEAR_VELOCITY_VALID | PoseFlags::ANGULAR_VELOCITY_VALID;
        let motion = Motion::reported(STATIONARY, &velocity, all);
        assert_eq!(motion.linear_velocity, None);
        assert_eq!(motion.angular_velocity, Some([0.0, 1.0, 0.0]));
        let motion = Motion::reported(STATIONARY, &velocity, PoseFlags::LINEAR_VELOCITY_VALID);
        assert_eq!(motion.angular_velocity, None);
    }

    /// Prediction 40 ms past the newest sample of a head that shakes its head
    /// (yaw 0.5 rad at 1 Hz) and sways (5 cm at 1.5 Hz), sampled at 90 Hz
    /// with 2 mrad and 0.5 mm of tracking noise on the pose and exact
    /// velocities. Returns the RMS error of orientation in radians and of
    /// position in meters, with and without the velocities.
    fn head_shake_errors(with_velocities: bool) -> (f32, f32) {
        use std::f32::consts::TAU;

        let yaw = |t: f32| 0.5 * (TAU * t).sin();
        let yaw_rate = |t: f32| 0.5 * TAU * (TAU * t).cos();
        let sway = |t: f32| 0.05 * (TAU * 1.5 * t).sin();
        let sway_rate = |t: f32| 0.05 * TAU * 1.5 * (TAU * 1.5 * t).cos();
        let mut noise = Noise(7);
        let mut history = PoseHistory::new();
        let (mut angle_squares, mut distance_squares) = (0.0, 0.0);
        let sample_count = 180;
        for i in 0..sample_count {
            let time_ns = i * 1_000_000_000 / 90;
            let t = fraction(time_ns, 1_000_000_000);
            let sampled = pose(
                yaw(t) + 0.002 * noise.next(),
                [sway(t) + 0.0005 * noise.next(), 1.6, 0.0],
            );
            let motion = if with_velocities {
                moving(sampled, [sway_rate(t), 0.0, 0.0], [0.0, yaw_rate(t), 0.0])
            } else {
                Motion::still(sampled)
            };
            history.push(time_ns, &motion);
            if i == 0 {
                continue;
            }
            let predicted = history.predict(time_ns + 40 * MS).pose;
            let ahead = t + 0.04;
            let truth = pose(yaw(ahead), [sway(ahead), 1.6, 0.0]);
            let angle = Quat::from_array(predicted.orientation)
                .angle_between(Quat::from_array(truth.orientation));
            let distance =
                Vec3::from_array(predicted.position).distance(Vec3::from_array(truth.position));
            angle_squares += angle * angle;
            distance_squares += distance * distance;
        }
        let count = fraction(sample_count - 1, 1);
        (
            (angle_squares / count).sqrt(),
            (distance_squares / count).sqrt(),
        )
    }

    #[test]
    fn reported_velocities_predict_a_head_shake_better_than_two_samples() {
        let (angle, distance) = head_shake_errors(true);
        let (estimated_angle, estimated_distance) = head_shake_errors(false);
        // Constant velocity misses the acceleration, 0.5 * a * (40 ms)^2. With
        // peaks of 19.7 rad/s^2 and 4.4 m/s^2 its RMS over a sine is 11.2 mrad
        // and 2.5 mm, before noise.
        assert!(angle < 0.012, "orientation RMS error {angle} rad");
        assert!(distance < 0.0027, "position RMS error {distance} m");
        // The estimate lags half a sample interval and amplifies the noise.
        assert!(
            angle < 0.8 * estimated_angle,
            "{angle} rad with velocities, {estimated_angle} rad without"
        );
        assert!(
            distance < 0.8 * estimated_distance,
            "{distance} m with velocities, {estimated_distance} m without"
        );
    }

    #[test]
    fn late_samples_are_dropped_and_old_ones_expire() {
        let mut history = PoseHistory::new();
        assert!(history.push(10 * MS, &Motion::still(pose(0.0, [1.0, 0.0, 0.0]))));
        assert!(!history.push(5 * MS, &Motion::still(pose(0.0, [9.0, 0.0, 0.0]))));
        assert!(!history.push(10 * MS, &Motion::still(pose(0.0, [9.0, 0.0, 0.0]))));
        assert_close(&history.predict(10 * MS).pose, &pose(0.0, [1.0, 0.0, 0.0]));

        for n in 0..=HISTORY {
            let n = i64::try_from(n).expect("small");
            history.push((20 + n) * MS, &Motion::still(pose(0.0, [0.0; 3])));
        }
        assert_eq!(history.len, HISTORY);
        assert_eq!(history.get(0).time_ns, 21 * MS);
    }
}
