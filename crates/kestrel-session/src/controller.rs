//! Controller poses and buttons the headset reported, for Monado's
//! controller devices.

use glam::Vec3;
use kestrel_proto::input::{Buttons, ControllerInput, ControllerPose};
use kestrel_proto::{Hand, PoseFlags};

use crate::pose::{Motion, PoseHistory};

/// Grip and aim predicted for one time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PredictedPoses {
    pub grip: Motion,
    pub aim: Motion,
    /// From the newest sample. Empty before the first one.
    pub flags: PoseFlags,
}

/// Buttons and axes of one controller, sampled at `time_ns` on the server's
/// monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputState {
    pub time_ns: i64,
    pub buttons: Buttons,
    pub trigger: f32,
    pub squeeze: f32,
    pub thumbstick: [f32; 2],
}

/// Both controllers, left first.
#[derive(Debug)]
pub struct Controllers {
    hands: [HandState; 2],
}

#[derive(Debug)]
struct HandState {
    grip: PoseHistory,
    aim: PoseHistory,
    flags: PoseFlags,
    input: Option<InputState>,
}

impl HandState {
    const fn new() -> Self {
        Self {
            grip: PoseHistory::new(),
            aim: PoseHistory::new(),
            flags: PoseFlags::empty(),
            input: None,
        }
    }
}

impl Controllers {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hands: [HandState::new(), HandState::new()],
        }
    }

    /// Adds poses sampled at `time_ns` on the server's clock. Samples older
    /// than the newest one are dropped. Returns whether the poses were
    /// added.
    pub fn push_pose(&mut self, time_ns: i64, pose: &ControllerPose) -> bool {
        let hand = &mut self.hands[pose.hand as usize];
        let grip = Motion::reported(pose.grip, &pose.velocity, pose.flags);
        let added = hand.grip.push(time_ns, &grip);
        if added {
            hand.aim.push(time_ns, &aim_motion(&grip, pose.aim));
            hand.flags = pose.flags;
        }
        added
    }

    /// Takes buttons and axes sampled at `time_ns` on the server's clock,
    /// unless newer ones have arrived. Returns whether the buttons or axes
    /// changed.
    pub fn push_input(&mut self, time_ns: i64, input: &ControllerInput) -> bool {
        let current = &mut self.hands[input.hand as usize].input;
        if current.is_some_and(|current| current.time_ns >= time_ns) {
            return false;
        }
        let state = InputState {
            time_ns,
            buttons: input.buttons,
            trigger: input.trigger,
            squeeze: input.squeeze,
            thumbstick: input.thumbstick,
        };
        let changed = current.is_none_or(|current| !current.same_controls(&state));
        *current = Some(state);
        changed
    }

    /// Grip and aim of `hand` at `at_ns`, extrapolated like the head pose.
    #[must_use]
    pub fn predict(&self, hand: Hand, at_ns: i64) -> PredictedPoses {
        let state = &self.hands[hand as usize];
        PredictedPoses {
            grip: state.grip.predict(at_ns),
            aim: state.aim.predict(at_ns),
            flags: state.flags,
        }
    }

    /// The newest buttons and axes of `hand`, if any arrived.
    #[must_use]
    pub fn input(&self, hand: Hand) -> Option<InputState> {
        self.hands[hand as usize].input
    }
}

/// The aim's motion from the grip's: the controller is rigid, so the aim
/// turns with the grip, and its linear velocity adds the grip's rotation
/// about the offset between them. Without the grip's angular velocity, the
/// aim's linear velocity is unknown.
fn aim_motion(grip: &Motion, aim: kestrel_proto::Pose) -> Motion {
    let linear_velocity =
        grip.linear_velocity
            .zip(grip.angular_velocity)
            .map(|(linear, angular)| {
                let offset = Vec3::from_array(aim.position) - Vec3::from_array(grip.pose.position);
                (Vec3::from_array(linear) + Vec3::from_array(angular).cross(offset)).to_array()
            });
    Motion {
        pose: aim,
        linear_velocity,
        angular_velocity: grip.angular_velocity,
    }
}

impl Default for Controllers {
    fn default() -> Self {
        Self::new()
    }
}

impl InputState {
    fn same_controls(&self, other: &Self) -> bool {
        (self.buttons, self.trigger, self.squeeze, self.thumbstick)
            == (
                other.buttons,
                other.trigger,
                other.squeeze,
                other.thumbstick,
            )
    }
}

#[cfg(test)]
mod tests {
    use kestrel_proto::{Pose, Velocity};

    use super::*;

    const MS: i64 = 1_000_000;

    fn pose(x: f32) -> Pose {
        Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [x, 1.0, 0.0],
        }
    }

    fn sample(hand: Hand, x: f32, flags: PoseFlags) -> ControllerPose {
        ControllerPose {
            time: 0,
            hand,
            flags,
            grip: pose(x),
            aim: pose(x + 1.0),
            velocity: Velocity::default(),
        }
    }

    fn input(hand: Hand, squeeze: f32) -> ControllerInput {
        ControllerInput {
            time: 0,
            hand,
            buttons: Buttons::empty(),
            trigger: 0.0,
            squeeze,
            thumbstick: [0.0; 2],
        }
    }

    #[test]
    fn nothing_is_tracked_before_the_first_sample() {
        let controllers = Controllers::new();
        assert_eq!(controllers.predict(Hand::Left, 0).flags, PoseFlags::empty());
        assert_eq!(controllers.input(Hand::Right), None);
    }

    #[test]
    fn grip_and_aim_are_extrapolated_per_hand() {
        let mut controllers = Controllers::new();
        let flags = PoseFlags::ORIENTATION_VALID | PoseFlags::POSITION_VALID;
        controllers.push_pose(0, &sample(Hand::Right, 0.0, flags));
        controllers.push_pose(10 * MS, &sample(Hand::Right, 0.1, flags));
        let right = controllers.predict(Hand::Right, 20 * MS);
        assert!((right.grip.pose.position[0] - 0.2).abs() < 1e-5);
        assert!((right.aim.pose.position[0] - 1.2).abs() < 1e-5);
        assert_eq!(right.flags, flags);
        assert_eq!(
            controllers.predict(Hand::Left, 20 * MS).flags,
            PoseFlags::empty()
        );
    }

    #[test]
    fn late_samples_keep_the_newest_flags() {
        let mut controllers = Controllers::new();
        controllers.push_pose(10 * MS, &sample(Hand::Left, 0.0, PoseFlags::POSITION_VALID));
        controllers.push_pose(5 * MS, &sample(Hand::Left, 9.0, PoseFlags::empty()));
        let left = controllers.predict(Hand::Left, 10 * MS);
        assert_eq!(left.flags, PoseFlags::POSITION_VALID);
        assert_eq!(left.grip.pose.position[0], 0.0);
    }

    #[test]
    fn aim_turns_with_the_grip() {
        let mut controllers = Controllers::new();
        let flags = PoseFlags::ORIENTATION_VALID
            | PoseFlags::POSITION_VALID
            | PoseFlags::LINEAR_VELOCITY_VALID
            | PoseFlags::ANGULAR_VELOCITY_VALID;
        // The aim sits 1 m along +X from the grip, which moves at 1 m/s
        // along -Z and turns at 1 rad/s about +Y, so the aim moves at
        // 1 m/s along -Z plus 1 m/s along -Z from the turn.
        let pose = ControllerPose {
            velocity: Velocity {
                linear: [0.0, 0.0, -1.0],
                angular: [0.0, 1.0, 0.0],
            },
            ..sample(Hand::Left, 0.0, flags)
        };
        controllers.push_pose(0, &pose);
        let left = controllers.predict(Hand::Left, 0);
        assert_eq!(left.grip.linear_velocity, Some([0.0, 0.0, -1.0]));
        assert_eq!(left.aim.linear_velocity, Some([0.0, 0.0, -2.0]));
        assert_eq!(left.aim.angular_velocity, Some([0.0, 1.0, 0.0]));

        let without_angular = ControllerPose {
            flags: flags - PoseFlags::ANGULAR_VELOCITY_VALID,
            ..pose
        };
        controllers.push_pose(MS, &without_angular);
        let left = controllers.predict(Hand::Left, MS);
        assert_eq!(left.grip.linear_velocity, Some([0.0, 0.0, -1.0]));
        assert_eq!(left.aim.linear_velocity, None);
    }

    #[test]
    fn inputs_report_changes_and_ignore_late_samples() {
        let mut controllers = Controllers::new();
        assert!(controllers.push_input(10 * MS, &input(Hand::Left, 1.0)));
        assert!(!controllers.push_input(20 * MS, &input(Hand::Left, 1.0)));
        assert!(!controllers.push_input(15 * MS, &input(Hand::Left, 0.0)));
        assert_eq!(
            controllers
                .input(Hand::Left)
                .map(|state| (state.time_ns, state.squeeze)),
            Some((20 * MS, 1.0))
        );
        assert!(controllers.push_input(30 * MS, &input(Hand::Left, 0.0)));
        assert_eq!(controllers.input(Hand::Right), None);
    }
}
