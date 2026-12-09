//! Controller poses, buttons and finger curls the headset reported, for
//! Monado's controller devices.

use glam::Vec3;
use kestrel_proto::input::{
    Buttons, ControllerInput, ControllerPose, FingerCurlFlags, FingerCurls,
};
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

/// How long a hand's newest finger curls stay current. The headset sends
/// them with every controller pose, so a gap this long means they stopped.
pub const FINGER_CURLS_TIMEOUT_NS: i64 = 100_000_000;

/// How far each finger of one hand is curled, from 0, straight, to 1, fully
/// curled.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Curls {
    pub thumb: f32,
    pub index: f32,
    pub middle: f32,
    pub ring: f32,
    pub little: f32,
}

/// Both controllers, left first.
#[derive(Debug)]
pub struct Controllers {
    hands: [HandState; 2],
    finger_tracking: bool,
}

#[derive(Debug)]
struct HandState {
    grip: PoseHistory,
    aim: PoseHistory,
    flags: PoseFlags,
    input: Option<InputState>,
    curls: Option<CurlSample>,
}

/// Finger curls sampled at `time_ns` on the server's clock.
#[derive(Debug, Clone, Copy)]
struct CurlSample {
    time_ns: i64,
    active: bool,
    thousandths: [u16; 5],
}

impl HandState {
    const fn new() -> Self {
        Self {
            grip: PoseHistory::new(),
            aim: PoseHistory::new(),
            flags: PoseFlags::empty(),
            input: None,
            curls: None,
        }
    }
}

impl Controllers {
    /// Finger tracking starts off.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hands: [HandState::new(), HandState::new()],
            finger_tracking: false,
        }
    }

    /// Whether apps get the finger curls the headset sends, after the
    /// `finger-tracking` setting.
    pub fn set_finger_tracking(&mut self, on: bool) {
        self.finger_tracking = on;
    }

    /// Whether finger tracking is on, as last set.
    #[must_use]
    pub const fn finger_tracking(&self) -> bool {
        self.finger_tracking
    }

    /// Forgets both controllers' poses, input and curls, as when the
    /// headset disconnects. Finger tracking stays as set.
    pub fn forget_hands(&mut self) {
        self.hands = [HandState::new(), HandState::new()];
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

    /// Takes finger curls sampled at `time_ns` on the server's clock, unless
    /// newer ones have arrived. Returns whether they were taken.
    pub fn push_curls(&mut self, time_ns: i64, fingers: &FingerCurls) -> bool {
        let current = &mut self.hands[fingers.hand as usize].curls;
        if current.is_some_and(|current| current.time_ns >= time_ns) {
            return false;
        }
        *current = Some(CurlSample {
            time_ns,
            active: fingers.flags.contains(FingerCurlFlags::ACTIVE),
            thousandths: fingers.curls,
        });
        true
    }

    /// The finger curls of `hand` at `now_ns` on the server's clock. There
    /// are none while finger tracking is off, before the first sample, after
    /// the headset cleared ACTIVE and once the newest sample is older than
    /// [`FINGER_CURLS_TIMEOUT_NS`].
    #[must_use]
    pub fn curls(&self, hand: Hand, now_ns: i64) -> Option<Curls> {
        let sample = self.hands[hand as usize].curls?;
        if !self.finger_tracking
            || !sample.active
            || now_ns.saturating_sub(sample.time_ns) > FINGER_CURLS_TIMEOUT_NS
        {
            return None;
        }
        let [thumb, index, middle, ring, little] = sample
            .thousandths
            .map(|curl| f32::from(curl.min(1000)) / 1000.0);
        Some(Curls {
            thumb,
            index,
            middle,
            ring,
            little,
        })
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

    fn fingers(hand: Hand, flags: FingerCurlFlags, index: u16) -> FingerCurls {
        FingerCurls {
            time: 0,
            hand,
            flags,
            curls: [0, index, 500, 1000, 2000],
        }
    }

    fn tracking_fingers() -> Controllers {
        let mut controllers = Controllers::new();
        controllers.set_finger_tracking(true);
        controllers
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

    #[test]
    fn curls_scale_to_one_per_hand() {
        let mut controllers = tracking_fingers();
        let right = fingers(Hand::Right, FingerCurlFlags::ACTIVE, 250);
        assert!(controllers.push_curls(10 * MS, &right));
        assert_eq!(
            controllers.curls(Hand::Right, 10 * MS),
            Some(Curls {
                thumb: 0.0,
                index: 0.25,
                middle: 0.5,
                ring: 1.0,
                little: 1.0,
            })
        );
        assert_eq!(controllers.curls(Hand::Left, 10 * MS), None);
    }

    #[test]
    fn late_curls_are_ignored() {
        let mut controllers = tracking_fingers();
        let open = fingers(Hand::Left, FingerCurlFlags::ACTIVE, 100);
        let closed = fingers(Hand::Left, FingerCurlFlags::ACTIVE, 900);
        assert!(controllers.push_curls(20 * MS, &open));
        assert!(!controllers.push_curls(15 * MS, &closed));
        assert!(!controllers.push_curls(20 * MS, &closed));
        let index = controllers
            .curls(Hand::Left, 20 * MS)
            .map(|curls| curls.index);
        assert_eq!(index, Some(0.1));
    }

    #[test]
    fn stale_curls_are_inactive() {
        let mut controllers = tracking_fingers();
        controllers.push_curls(10 * MS, &fingers(Hand::Left, FingerCurlFlags::ACTIVE, 100));
        assert!(controllers.curls(Hand::Left, 110 * MS).is_some());
        assert_eq!(controllers.curls(Hand::Left, 111 * MS), None);
    }

    #[test]
    fn curls_are_inactive_once_the_headset_clears_active() {
        let mut controllers = tracking_fingers();
        controllers.push_curls(10 * MS, &fingers(Hand::Left, FingerCurlFlags::ACTIVE, 100));
        controllers.push_curls(20 * MS, &fingers(Hand::Left, FingerCurlFlags::empty(), 100));
        assert_eq!(controllers.curls(Hand::Left, 20 * MS), None);
    }

    #[test]
    fn curls_are_inactive_while_finger_tracking_is_off() {
        let mut controllers = Controllers::new();
        controllers.push_curls(10 * MS, &fingers(Hand::Left, FingerCurlFlags::ACTIVE, 100));
        assert_eq!(controllers.curls(Hand::Left, 10 * MS), None);
        controllers.set_finger_tracking(true);
        assert!(controllers.curls(Hand::Left, 10 * MS).is_some());
        controllers.set_finger_tracking(false);
        assert_eq!(controllers.curls(Hand::Left, 10 * MS), None);
    }

    #[test]
    fn forgetting_the_hands_keeps_finger_tracking() {
        let mut controllers = tracking_fingers();
        controllers.push_curls(10 * MS, &fingers(Hand::Left, FingerCurlFlags::ACTIVE, 100));
        controllers.forget_hands();
        assert!(controllers.finger_tracking());
        assert_eq!(controllers.curls(Hand::Left, 10 * MS), None);
        assert!(controllers.push_curls(5 * MS, &fingers(Hand::Left, FingerCurlFlags::ACTIVE, 100)));
    }
}
