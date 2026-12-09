//! Finger curls from the joints of `XR_EXT_hand_tracking`.

use openxr as xr;

/// Joint indices (`XrHandJointEXT`) of each finger from its metacarpal to
/// its tip: thumb, index, middle, ring and little finger.
const CHAINS: [&[usize]; 5] = [
    &[2, 3, 4, 5],
    &[6, 7, 8, 9, 10],
    &[11, 12, 13, 14, 15],
    &[16, 17, 18, 19, 20],
    &[21, 22, 23, 24, 25],
];

/// Flexion of each finger, in degrees, that counts as straight and as fully
/// curled: the extremes SteamVR 2.19.5 gave for the Steam Frame's
/// controllers (results/frame-hand-tracking.md), with the thumb's -1° rounded
/// up to 0.
const FLEXION_RANGES: [(f32, f32); 5] = [
    (0.0, 118.0),
    (7.0, 277.0),
    (22.0, 284.0),
    (42.0, 278.0),
    (30.0, 251.0),
];

/// How far each finger curls, thumb first, in thousandths from 0, straight,
/// to 1000, fully curled.
pub(crate) fn curls(joints: &[xr::sys::HandJointLocationEXT; xr::HAND_JOINT_COUNT]) -> [u16; 5] {
    std::array::from_fn(|finger| {
        let (straight, curled) = FLEXION_RANGES[finger];
        let share = (flexion(joints, CHAINS[finger]) - straight) / (curled - straight);
        if share.is_nan() {
            return 0;
        }
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the share is clamped to 0 to 1"
        )]
        let thousandths = (share.clamp(0.0, 1.0) * 1000.0).round() as u16;
        thousandths
    })
}

/// The finger's bend toward the palm summed over its knuckles, in degrees:
/// two for the thumb and three for the others. Joint space has -Z toward
/// the fingertip and +Y out of the back of the finger, so curling turns the
/// next bone's -Z toward -Y.
fn flexion(joints: &[xr::sys::HandJointLocationEXT], chain: &[usize]) -> f32 {
    chain
        .windows(2)
        .take(chain.len() - 2)
        .map(|pair| {
            let parent = quat(joints[pair[0]].pose.orientation);
            let child = quat(joints[pair[1]].pose.orientation);
            let [_, y, z] = rotate(multiply(conjugate(parent), child), [0.0, 0.0, -1.0]);
            (-y).atan2(-z).to_degrees()
        })
        .sum()
}

fn quat(q: xr::Quaternionf) -> [f32; 4] {
    [q.x, q.y, q.z, q.w]
}

fn conjugate([x, y, z, w]: [f32; 4]) -> [f32; 4] {
    [-x, -y, -z, w]
}

fn multiply([ax, ay, az, aw]: [f32; 4], [bx, by, bz, bw]: [f32; 4]) -> [f32; 4] {
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

fn rotate(q: [f32; 4], [vx, vy, vz]: [f32; 3]) -> [f32; 3] {
    let [x, y, z, _] = multiply(multiply(q, [vx, vy, vz, 0.0]), conjugate(q));
    [x, y, z]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joint([x, y, z, w]: [f32; 4]) -> xr::sys::HandJointLocationEXT {
        xr::sys::HandJointLocationEXT {
            location_flags: xr::SpaceLocationFlags::EMPTY,
            pose: xr::Posef {
                orientation: xr::Quaternionf { x, y, z, w },
                position: xr::Vector3f::default(),
            },
            radius: 0.0,
        }
    }

    fn about_x(degrees: f32) -> [f32; 4] {
        let half = degrees.to_radians() / 2.0;
        [half.sin(), 0.0, 0.0, half.cos()]
    }

    fn about_y(degrees: f32) -> [f32; 4] {
        let half = degrees.to_radians() / 2.0;
        [0.0, half.sin(), 0.0, half.cos()]
    }

    fn straight_hand() -> [xr::sys::HandJointLocationEXT; xr::HAND_JOINT_COUNT] {
        [joint([0.0, 0.0, 0.0, 1.0]); xr::HAND_JOINT_COUNT]
    }

    /// `hand` with each bone of `finger` turned `step` degrees further
    /// toward the palm than the one before it.
    fn bend(
        hand: &mut [xr::sys::HandJointLocationEXT; xr::HAND_JOINT_COUNT],
        finger: usize,
        step: f32,
    ) {
        for (bone, &index) in CHAINS[finger].iter().enumerate() {
            #[expect(clippy::cast_precision_loss, reason = "a bone index is tiny")]
            let angle = -step * bone as f32;
            hand[index] = joint(about_x(angle));
        }
    }

    #[test]
    fn flexion_adds_up_over_the_knuckles() {
        let mut hand = straight_hand();
        bend(&mut hand, 1, 30.0);
        bend(&mut hand, 0, 30.0);
        assert!((flexion(&hand, CHAINS[1]) - 90.0).abs() < 0.01);
        assert!((flexion(&hand, CHAINS[0]) - 60.0).abs() < 0.01);
    }

    #[test]
    fn the_tip_bone_does_not_count() {
        let mut hand = straight_hand();
        hand[10] = joint(about_x(-45.0));
        assert!(flexion(&hand, CHAINS[1]).abs() < 0.01);
    }

    #[test]
    fn spread_is_not_flexion() {
        let mut hand = straight_hand();
        hand[7] = joint(about_y(20.0));
        assert!(flexion(&hand, CHAINS[1]).abs() < 0.01);
    }

    #[test]
    fn curls_span_the_measured_ranges() {
        let mut hand = straight_hand();
        assert_eq!(curls(&hand), [0; 5], "flexion below a range is straight");
        // Index 7 to 277: 142 degrees is halfway.
        bend(&mut hand, 1, 142.0 / 3.0);
        // Thumb 0 to 118: 59 degrees is halfway.
        bend(&mut hand, 0, 59.0 / 2.0);
        // Little 30 to 251: past its end is fully curled.
        bend(&mut hand, 4, 100.0);
        assert_eq!(curls(&hand), [500, 500, 0, 0, 1000]);
    }

    #[test]
    fn a_non_finite_joint_is_straight() {
        let mut hand = straight_hand();
        hand[12] = joint([f32::NAN; 4]);
        assert_eq!(curls(&hand)[2], 0);
    }
}
