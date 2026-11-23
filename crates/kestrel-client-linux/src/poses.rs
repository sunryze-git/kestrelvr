//! Head poses for the desktop: stationary, a scripted slow head turn, and
//! mouse look on top of either.

use std::f32::consts::TAU;
use std::sync::{Arc, Mutex, PoisonError};

use kestrel_client::PoseSource;
use kestrel_proto::input::{HeadPose, InputRecord};
use kestrel_proto::{Pose, PoseFlags, Velocity};

/// Standing eye height in meters.
const EYE_HEIGHT: f32 = 1.6;

/// The scripted turn swings this far to each side, in radians.
const MOTION_AMPLITUDE: f32 = 0.35;

/// One full swing of the scripted turn takes this long, in seconds.
const MOTION_PERIOD: f32 = 8.0;

/// Head rotation from mouse dragging, in radians.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Look {
    pub yaw: f32,
    pub pitch: f32,
}

#[derive(Debug)]
pub struct DesktopPoses {
    motion: bool,
    look: Arc<Mutex<Look>>,
    start: Option<i64>,
}

impl DesktopPoses {
    pub fn new(motion: bool, look: Arc<Mutex<Look>>) -> Self {
        Self {
            motion,
            look,
            start: None,
        }
    }
}

impl PoseSource for DesktopPoses {
    fn sample(&mut self, time: i64, records: &mut Vec<InputRecord>) {
        let look = *self.look.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut yaw, mut yaw_rate) = (look.yaw, 0.0);
        if self.motion {
            #[expect(
                clippy::cast_precision_loss,
                reason = "seconds since start stay far below f32 precision limits"
            )]
            let seconds = time.saturating_sub(*self.start.get_or_insert(time)) as f32 / 1e9;
            let phase = TAU * seconds / MOTION_PERIOD;
            yaw += MOTION_AMPLITUDE * phase.sin();
            yaw_rate = MOTION_AMPLITUDE * TAU / MOTION_PERIOD * phase.cos();
        }
        let mut flags = PoseFlags::ORIENTATION_VALID
            | PoseFlags::ORIENTATION_TRACKED
            | PoseFlags::POSITION_VALID
            | PoseFlags::POSITION_TRACKED;
        if self.motion {
            flags |= PoseFlags::ANGULAR_VELOCITY_VALID;
        }
        records.push(InputRecord::HeadPose(HeadPose {
            time,
            flags,
            pose: Pose {
                orientation: yaw_pitch_quaternion(yaw, look.pitch),
                position: [0.0, EYE_HEIGHT, 0.0],
            },
            velocity: Velocity {
                linear: [0.0; 3],
                angular: [0.0, yaw_rate, 0.0],
            },
        }));
    }
}

/// Rotation by `yaw` about +Y, then `pitch` about +X, as `x, y, z, w`.
fn yaw_pitch_quaternion(yaw: f32, pitch: f32) -> [f32; 4] {
    let (sy, cy) = (yaw / 2.0).sin_cos();
    let (sp, cp) = (pitch / 2.0).sin_cos();
    [cy * sp, sy * cp, -sy * sp, cy * cp]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(poses: &mut DesktopPoses, time: i64) -> HeadPose {
        let mut records = Vec::new();
        poses.sample(time, &mut records);
        match records.as_slice() {
            [InputRecord::HeadPose(head)] => *head,
            other => panic!("expected one head pose, got {other:?}"),
        }
    }

    #[test]
    fn stationary_head_looks_ahead() {
        let mut poses = DesktopPoses::new(false, Arc::default());
        let pose = head(&mut poses, 5).pose;
        assert_eq!(pose.orientation, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(pose.position, [0.0, EYE_HEIGHT, 0.0]);
    }

    #[test]
    fn motion_turns_the_head_and_reports_its_rate() {
        let mut poses = DesktopPoses::new(true, Arc::default());
        head(&mut poses, 0);
        let quarter = 2_000_000_000;
        let turned = head(&mut poses, quarter);
        let expected = yaw_pitch_quaternion(MOTION_AMPLITUDE, 0.0);
        for (got, want) in turned.pose.orientation.iter().zip(expected) {
            assert!((got - want).abs() < 1e-5, "{got} != {want}");
        }
        assert!(turned.velocity.angular[1].abs() < 1e-5);
        assert!(turned.flags.contains(PoseFlags::ANGULAR_VELOCITY_VALID));
    }

    #[test]
    fn mouse_look_adds_pitch() {
        let look = Arc::new(Mutex::new(Look {
            yaw: 0.0,
            pitch: 0.3,
        }));
        let mut poses = DesktopPoses::new(false, look);
        let [x, _, _, w] = head(&mut poses, 0).pose.orientation;
        assert!((x - 0.15_f32.sin()).abs() < 1e-6);
        assert!((w - 0.15_f32.cos()).abs() < 1e-6);
    }
}
