//! A scripted hand for `--hand-joints`: the 26 joints of `XR_EXT_hand_tracking`
//! from fixed bone lengths and how far each finger curls, placed in the
//! grip space of the controller the hand holds.

use glam::{Quat, Vec3};
use kestrel_proto::input::{HAND_JOINT_COUNT, HandJoint};
use kestrel_proto::{Hand, Pose};

/// The left wrist joint in the grip's space, where SteamVR 2.19.5 puts it on
/// the Steam Frame (docs/results/frame-hand-tracking.md). In joint space -Z
/// points to the fingers and +Y out of the back of the hand.
const LEFT_WRIST_IN_GRIP: (Vec3, Quat) = (
    Vec3::new(-0.0309, 0.0439, 0.0631),
    Quat::from_xyzw(-0.1918, 0.0898, 0.6448, 0.7344),
);

/// One finger of the left hand in wrist space: where its first joint sits,
/// its spread about the wrist's Y axis in radians, its bone lengths in
/// meters from the metacarpal on, how far each knuckle bends when fully
/// curled in radians, and its joint radius in meters.
struct Finger {
    base: Vec3,
    spread: f32,
    bones: &'static [f32],
    bends: &'static [f32],
    radius: f32,
}

/// Thumb, index, middle, ring and little finger, in `XrHandJointEXT` order.
/// The left hand's thumb is on its +X side.
const FINGERS: [Finger; 5] = [
    Finger {
        base: Vec3::new(0.02, -0.01, -0.02),
        spread: -0.7,
        bones: &[0.045, 0.035, 0.03],
        bends: &[0.3, 0.7, 0.9],
        radius: 0.010,
    },
    Finger {
        base: Vec3::new(0.012, 0.0, -0.01),
        spread: -0.08,
        bones: &[0.065, 0.04, 0.025, 0.022],
        bends: &[0.0, 1.4, 1.7, 1.2],
        radius: 0.008,
    },
    Finger {
        base: Vec3::new(0.0, 0.0, -0.01),
        spread: 0.0,
        bones: &[0.064, 0.045, 0.028, 0.024],
        bends: &[0.0, 1.4, 1.7, 1.2],
        radius: 0.008,
    },
    Finger {
        base: Vec3::new(-0.012, 0.0, -0.01),
        spread: 0.08,
        bones: &[0.06, 0.042, 0.027, 0.023],
        bends: &[0.0, 1.4, 1.7, 1.2],
        radius: 0.007,
    },
    Finger {
        base: Vec3::new(-0.022, -0.003, -0.01),
        spread: 0.18,
        bones: &[0.055, 0.033, 0.019, 0.021],
        bends: &[0.0, 1.4, 1.6, 1.2],
        radius: 0.006,
    },
];

/// The joints of `hand` holding its controller, in the grip's space, with
/// the thumb, index, middle, ring and little finger each curled by its
/// share from 0, straight, to 1, closed.
pub fn joints(hand: Hand, curls: [f32; 5]) -> [HandJoint; HAND_JOINT_COUNT] {
    let (wrist_position, wrist_orientation) = LEFT_WRIST_IN_GRIP;
    let in_wrist = left_joints(curls);
    std::array::from_fn(|index| {
        let (position, orientation, radius) = in_wrist[index];
        let pose = mirrored(
            hand,
            wrist_position + wrist_orientation * position,
            wrist_orientation * orientation,
        );
        HandJoint::new(&pose, radius)
    })
}

/// The right hand mirrors the left across the grip's X axis.
fn mirrored(hand: Hand, position: Vec3, orientation: Quat) -> Pose {
    match hand {
        Hand::Left => Pose {
            orientation: orientation.to_array(),
            position: position.to_array(),
        },
        Hand::Right => Pose {
            orientation: [orientation.x, -orientation.y, -orientation.z, orientation.w],
            position: [-position.x, position.y, position.z],
        },
    }
}

/// The left hand's joints in wrist space, each a position, an orientation
/// and a radius in meters.
fn left_joints(curls: [f32; 5]) -> [(Vec3, Quat, f32); HAND_JOINT_COUNT] {
    let mut joints = [(Vec3::ZERO, Quat::IDENTITY, 0.0); HAND_JOINT_COUNT];
    joints[1] = (Vec3::ZERO, Quat::IDENTITY, 0.012);
    let mut next = 2;
    for (finger, curl) in FINGERS.iter().zip(curls) {
        let mut position = finger.base;
        let mut orientation = Quat::from_rotation_y(finger.spread);
        for (bone, bend) in finger.bones.iter().zip(finger.bends) {
            // Curling turns each bone about its joint's X axis toward the
            // palm, which is -Y.
            orientation *= Quat::from_rotation_x(-bend * curl.clamp(0.0, 1.0));
            joints[next] = (position, orientation, finger.radius);
            position += orientation * Vec3::new(0.0, 0.0, -bone);
            next += 1;
        }
        joints[next] = (position, orientation, finger.radius * 0.8);
        next += 1;
    }
    // The palm joint is halfway along the middle finger's metacarpal.
    let (metacarpal, orientation, _) = joints[11];
    let (proximal, ..) = joints[12];
    joints[0] = ((metacarpal + proximal) / 2.0, orientation, 0.012);
    joints
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Joint indices of each finger from its first joint to its tip.
    const CHAINS: [std::ops::RangeInclusive<usize>; 5] = [2..=5, 6..=10, 11..=15, 16..=20, 21..=25];

    fn distance(joints: &[(Vec3, Quat, f32)], a: usize, b: usize) -> f32 {
        joints[a].0.distance(joints[b].0)
    }

    #[test]
    fn bones_keep_their_length_as_fingers_curl() {
        let open = left_joints([0.0; 5]);
        let closed = left_joints([1.0; 5]);
        for chain in CHAINS {
            for joint in *chain.start()..*chain.end() {
                let length = distance(&open, joint, joint + 1);
                assert!(length > 0.01, "joint {joint}");
                assert!((distance(&closed, joint, joint + 1) - length).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn a_closed_hand_brings_the_tips_toward_the_palm() {
        let open = left_joints([0.0; 5]);
        let closed = left_joints([1.0; 5]);
        for tip in [10, 15, 20, 25] {
            assert!(open[tip].0.z < -0.13, "tip {tip} points to the fingers");
            assert!(distance(&closed, 0, tip) < distance(&open, 0, tip) / 2.0);
            assert!(closed[tip].0.y < 0.0, "tip {tip} curls to the palm");
        }
    }

    #[test]
    fn the_right_hand_mirrors_the_left_across_the_grip() {
        let curls = [0.2, 0.4, 0.6, 0.8, 1.0];
        let left = joints(Hand::Left, curls);
        let right = joints(Hand::Right, curls);
        for (left, right) in left.iter().zip(&right) {
            let [lx, ly, lz] = left.position;
            assert_eq!(right.position, [-lx, ly, lz]);
            assert_eq!(left.radius, right.radius);
        }
        // The wrist sits where SteamVR puts it, in tenths of a millimeter.
        assert_eq!(left[1].position, [-309, 439, 631]);
    }
}
