//! Controller poses and buttons, and the joints of the hands holding the
//! controllers, that the headset reported, for Monado's controller devices.

use glam::{Quat, Vec3};
use kestrel_proto::input::{
    Buttons, ControllerInput, ControllerPose, HAND_JOINT_COUNT, HandJoint, HandJointFlags,
    HandJoints,
};
use kestrel_proto::{Hand, Pose, PoseFlags};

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

/// How long a hand's newest joints stay current. The headset sends them
/// with every controller pose, so a gap this long means they stopped.
pub const HAND_JOINTS_TIMEOUT_NS: i64 = 100_000_000;

/// Both controllers, left first.
#[derive(Debug)]
pub struct Controllers {
    hands: [HandState; 2],
    finger_tracking: bool,
    steam_frame: bool,
}

#[derive(Debug)]
struct HandState {
    grip: PoseHistory,
    aim: PoseHistory,
    flags: PoseFlags,
    input: Option<InputState>,
    joints: Option<JointSample>,
}

/// A hand's joints in its controller's grip space, sampled at `time_ns` on
/// the server's clock.
#[derive(Debug, Clone, Copy)]
struct JointSample {
    time_ns: i64,
    active: bool,
    joints: [HandJoint; HAND_JOINT_COUNT],
}

impl HandState {
    const fn new() -> Self {
        Self {
            grip: PoseHistory::new(),
            aim: PoseHistory::new(),
            flags: PoseFlags::empty(),
            input: None,
            joints: None,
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
            steam_frame: false,
        }
    }

    /// Whether apps get the hand joints the headset sends, after the
    /// `finger-tracking` setting.
    pub fn set_finger_tracking(&mut self, on: bool) {
        self.finger_tracking = on;
    }

    /// Whether the controllers are a Steam Frame's. Their joints are then
    /// moved onto the grip of the Oculus Touch controller apps see, by
    /// [`touch_grip_from_frame_grip`].
    pub fn set_steam_frame(&mut self, on: bool) {
        self.steam_frame = on;
    }

    /// Whether finger tracking is on, as last set.
    #[must_use]
    pub const fn finger_tracking(&self) -> bool {
        self.finger_tracking
    }

    /// Forgets both controllers' poses and input and both hands' joints, as
    /// when the headset disconnects. Finger tracking stays as set.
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

    /// Takes hand joints sampled at `time_ns` on the server's clock, unless
    /// newer ones have arrived. Returns whether they were taken.
    pub fn push_joints(&mut self, time_ns: i64, hand: &HandJoints) -> bool {
        let current = &mut self.hands[hand.hand as usize].joints;
        if current.is_some_and(|current| current.time_ns >= time_ns) {
            return false;
        }
        *current = Some(JointSample {
            time_ns,
            active: hand.flags.contains(HandJointFlags::ACTIVE),
            joints: hand.joints,
        });
        true
    }

    /// The joints of `hand` at `now_ns` on the server's clock, in its
    /// controller's grip space. There are none while finger tracking is
    /// off, before the first sample, after the headset cleared ACTIVE and
    /// once the newest sample is older than [`HAND_JOINTS_TIMEOUT_NS`]. A
    /// Steam Frame's joints are moved onto the Touch grip apps see.
    #[must_use]
    pub fn joints(&self, hand: Hand, now_ns: i64) -> Option<[HandJoint; HAND_JOINT_COUNT]> {
        let sample = self.hands[hand as usize].joints?;
        if !self.finger_tracking
            || !sample.active
            || now_ns.saturating_sub(sample.time_ns) > HAND_JOINTS_TIMEOUT_NS
        {
            return None;
        }
        if !self.steam_frame {
            return Some(sample.joints);
        }
        let (rotation, translation) = touch_grip_from_frame_grip(hand);
        Some(sample.joints.map(|joint| {
            let pose = joint.pose();
            let moved = Pose {
                orientation: (rotation * Quat::from_array(pose.orientation)).to_array(),
                position: (rotation * Vec3::from_array(pose.position) + translation).to_array(),
            };
            HandJoint::new(&moved, joint.radius_m())
        }))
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

/// Where a right controller's `openxr_grip` sits on the controller in
/// SteamVR's render models: the turn about x in degrees, then the position
/// in meters. A left controller's is mirrored in x.
struct GripOnController {
    turn_x_deg: f32,
    position: [f32; 3],
}

/// From `drivers/frame_controller/resources/rendermodels/frame_controller_right/frame_controller_right.json`
/// in SteamVR.
const FRAME_GRIP: GripOnController = GripOnController {
    turn_x_deg: 2.8091,
    position: [0.003_117, -0.004_277, 0.099_501],
};

/// From `resources/rendermodels/oculus_quest2_controller_right/oculus_quest2_controller_right.json`
/// in SteamVR. xrizer uses the same offset to find the controller from the
/// grip (`offset_grip_pose` in `src/input/profiles/oculus_touch.rs`).
const TOUCH_GRIP: GripOnController = GripOnController {
    turn_x_deg: 20.6,
    position: [-0.007, -0.001_829_41, 0.101_948_2],
};

impl GripOnController {
    fn on(&self, hand: Hand) -> (Quat, Vec3) {
        let [x, y, z] = self.position;
        let x = match hand {
            Hand::Left => -x,
            Hand::Right => x,
        };
        (
            Quat::from_rotation_x(self.turn_x_deg.to_radians()),
            Vec3::new(x, y, z),
        )
    }
}

/// The rotation and translation that take a pose in a Steam Frame
/// controller's grip space to the grip space of the Oculus Touch controller
/// apps see in its place, keeping it at the same spot on the controller.
///
/// The Frame reports its hand joints in its own grip space. xrizer, and
/// with it every OpenVR app, finds the controller from the grip with the
/// Touch's offset and places the hand on it, so joints left in the Frame's
/// grip space sit 17.8 degrees and about 10 mm off the hand the app draws
/// without finger tracking.
fn touch_grip_from_frame_grip(hand: Hand) -> (Quat, Vec3) {
    let (frame_turn, frame_position) = FRAME_GRIP.on(hand);
    let (touch_turn, touch_position) = TOUCH_GRIP.on(hand);
    let rotation = touch_turn.inverse() * frame_turn;
    (
        rotation,
        touch_turn.inverse() * (frame_position - touch_position),
    )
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

    /// A hand with joint 1, the wrist, at `wrist_x` tenths of a millimeter.
    fn hand_joints(hand: Hand, flags: HandJointFlags, wrist_x: i16) -> HandJoints {
        let mut joints = [HandJoint::default(); HAND_JOINT_COUNT];
        joints[1].position[0] = wrist_x;
        HandJoints {
            time: 0,
            hand,
            flags,
            joints,
        }
    }

    fn wrist_x(controllers: &Controllers, hand: Hand, now_ns: i64) -> Option<i16> {
        controllers
            .joints(hand, now_ns)
            .map(|joints| joints[1].position[0])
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
    fn joints_are_kept_per_hand() {
        let mut controllers = tracking_fingers();
        let right = hand_joints(Hand::Right, HandJointFlags::ACTIVE, 250);
        assert!(controllers.push_joints(10 * MS, &right));
        assert_eq!(controllers.joints(Hand::Right, 10 * MS), Some(right.joints));
        assert_eq!(controllers.joints(Hand::Left, 10 * MS), None);
    }

    #[test]
    fn late_joints_are_ignored() {
        let mut controllers = tracking_fingers();
        let open = hand_joints(Hand::Left, HandJointFlags::ACTIVE, 100);
        let closed = hand_joints(Hand::Left, HandJointFlags::ACTIVE, 900);
        assert!(controllers.push_joints(20 * MS, &open));
        assert!(!controllers.push_joints(15 * MS, &closed));
        assert!(!controllers.push_joints(20 * MS, &closed));
        assert_eq!(wrist_x(&controllers, Hand::Left, 20 * MS), Some(100));
    }

    #[test]
    fn stale_joints_are_inactive() {
        let mut controllers = tracking_fingers();
        controllers.push_joints(
            10 * MS,
            &hand_joints(Hand::Left, HandJointFlags::ACTIVE, 100),
        );
        assert!(controllers.joints(Hand::Left, 110 * MS).is_some());
        assert_eq!(controllers.joints(Hand::Left, 111 * MS), None);
    }

    #[test]
    fn joints_are_inactive_once_the_headset_clears_active() {
        let mut controllers = tracking_fingers();
        controllers.push_joints(
            10 * MS,
            &hand_joints(Hand::Left, HandJointFlags::ACTIVE, 100),
        );
        controllers.push_joints(
            20 * MS,
            &hand_joints(Hand::Left, HandJointFlags::empty(), 0),
        );
        assert_eq!(controllers.joints(Hand::Left, 20 * MS), None);
    }

    #[test]
    fn joints_are_inactive_while_finger_tracking_is_off() {
        let mut controllers = Controllers::new();
        controllers.push_joints(
            10 * MS,
            &hand_joints(Hand::Left, HandJointFlags::ACTIVE, 100),
        );
        assert_eq!(controllers.joints(Hand::Left, 10 * MS), None);
        controllers.set_finger_tracking(true);
        assert!(controllers.joints(Hand::Left, 10 * MS).is_some());
        controllers.set_finger_tracking(false);
        assert_eq!(controllers.joints(Hand::Left, 10 * MS), None);
    }

    #[test]
    fn steam_frame_joints_move_to_the_touch_grip() {
        let mut controllers = tracking_fingers();
        controllers.set_steam_frame(true);
        // A joint at each Frame grip's origin lands where that grip sits in
        // the Touch's grip space: turned 17.79 degrees back about x, about
        // 10 mm toward the outside of the hand.
        for (hand, outward) in [(Hand::Left, -1.0), (Hand::Right, 1.0)] {
            controllers.push_joints(10 * MS, &hand_joints(hand, HandJointFlags::ACTIVE, 0));
            let wrist = controllers.joints(hand, 10 * MS).expect("joints")[1].pose();
            let (axis, angle) = Quat::from_array(wrist.orientation).to_axis_angle();
            assert!(axis.abs_diff_eq(Vec3::NEG_X, 1e-3), "{axis}");
            assert!((angle.to_degrees() - 17.79).abs() < 0.01, "{angle}");
            let position = Vec3::from_array(wrist.position);
            let expected = Vec3::new(outward * 0.010_117, -0.003_15, -0.001_43);
            assert!(position.abs_diff_eq(expected, 2e-4), "{position}");
        }
    }

    #[test]
    fn other_headsets_joints_stay_in_the_grip_they_came_in() {
        let mut controllers = tracking_fingers();
        let left = hand_joints(Hand::Left, HandJointFlags::ACTIVE, 100);
        controllers.push_joints(10 * MS, &left);
        assert_eq!(controllers.joints(Hand::Left, 10 * MS), Some(left.joints));
    }

    #[test]
    fn forgetting_the_hands_keeps_finger_tracking() {
        let mut controllers = tracking_fingers();
        let left = hand_joints(Hand::Left, HandJointFlags::ACTIVE, 100);
        controllers.push_joints(10 * MS, &left);
        controllers.forget_hands();
        assert!(controllers.finger_tracking());
        assert_eq!(controllers.joints(Hand::Left, 10 * MS), None);
        assert!(controllers.push_joints(5 * MS, &left));
    }
}
