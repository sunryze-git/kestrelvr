//! Head and controller poses for the desktop: a stationary or slowly turning
//! head with mouse look on top, and two controllers that follow the head
//! with the buttons the keyboard or a script holds.

use std::f32::consts::TAU;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use glam::{Quat, Vec3};
use kestrel_client::PoseSource;
use kestrel_proto::input::{ControllerPose, Haptics, HeadPose, InputRecord};
use kestrel_proto::{Hand, Pose, PoseFlags, Velocity};

use crate::controls::{self, Held, Names};

/// Standing eye height in meters.
const EYE_HEIGHT: f32 = 1.6;

/// The scripted turn swings this far to each side, in radians.
const MOTION_AMPLITUDE: f32 = 0.35;

/// One full swing of the scripted turn takes this long, in seconds.
const MOTION_PERIOD: f32 = 8.0;

/// Grip of the left controller relative to the head, in meters: in front of
/// the body at waist height. The right one is mirrored.
const LEFT_GRIP_OFFSET: Vec3 = Vec3::new(-0.2, -0.45, -0.35);

/// Aim relative to the grip, along the controller's forward axis.
const AIM_OFFSET: Vec3 = Vec3::new(0.0, 0.0, -0.05);

/// How long a vibration of the shortest duration counts as running, for
/// the log. Monado's OpenXR state tracker stops such a pulse after 100 ms.
const SHORTEST_VIBRATION: Duration = Duration::from_millis(100);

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
    /// Controls held on the keyboard.
    keys: Arc<Mutex<Held>>,
    /// Press controls from [`controls::scripted`] as well.
    script: bool,
    start: Option<i64>,
    /// Held controls at the last sample, to log changes.
    held: Held,
    /// When the last vibration of each hand ends, left first, until the
    /// server stops it.
    vibrating_until: [Option<Instant>; 2],
}

impl DesktopPoses {
    pub fn new(motion: bool, look: Arc<Mutex<Look>>, keys: Arc<Mutex<Held>>, script: bool) -> Self {
        Self {
            motion,
            look,
            keys,
            script,
            start: None,
            held: Held::new(),
            vibrating_until: [None; 2],
        }
    }

    fn head(&mut self, time: i64) -> HeadPose {
        let look = *self.look.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut yaw, mut yaw_rate) = (look.yaw, 0.0);
        if self.motion {
            let phase = TAU * self.seconds(time) / MOTION_PERIOD;
            yaw += MOTION_AMPLITUDE * phase.sin();
            yaw_rate = MOTION_AMPLITUDE * TAU / MOTION_PERIOD * phase.cos();
        }
        let mut flags = tracked();
        if self.motion {
            flags |= PoseFlags::ANGULAR_VELOCITY_VALID;
        }
        HeadPose {
            time,
            flags,
            pose: Pose {
                orientation: (Quat::from_rotation_y(yaw) * Quat::from_rotation_x(look.pitch))
                    .to_array(),
                position: [0.0, EYE_HEIGHT, 0.0],
            },
            velocity: Velocity {
                linear: [0.0; 3],
                angular: [0.0, yaw_rate, 0.0],
            },
        }
    }

    /// Seconds since the first sample.
    #[expect(
        clippy::cast_precision_loss,
        reason = "seconds since start stay far below f32 precision limits"
    )]
    fn seconds(&mut self, time: i64) -> f32 {
        time.saturating_sub(*self.start.get_or_insert(time)) as f32 / 1e9
    }

    /// The controls held now, logged when they change.
    fn held(&mut self, time: i64) -> Held {
        let mut held = self
            .keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if self.script {
            held.extend(controls::scripted(f64::from(self.seconds(time))));
        }
        if held != self.held {
            tracing::info!("controls held: {}", Names(&held));
            self.held.clone_from(&held);
        }
        held
    }
}

impl PoseSource for DesktopPoses {
    fn sample(&mut self, time: i64, records: &mut Vec<InputRecord>) {
        let head = self.head(time);
        let controls = self.held(time);
        records.push(InputRecord::HeadPose(head));
        for hand in [Hand::Left, Hand::Right] {
            let (grip, aim) = controller_poses(&head.pose, hand);
            records.push(InputRecord::ControllerPose(ControllerPose {
                time,
                hand,
                flags: tracked(),
                grip,
                aim,
                velocity: Velocity::default(),
            }));
            records.push(InputRecord::ControllerInput(controls::input(
                &controls, hand, time,
            )));
        }
    }

    fn haptics(&mut self, haptics: &Haptics) {
        let now = Instant::now();
        let side = match haptics.hand {
            Hand::Left => "left",
            Hand::Right => "right",
        };
        let until = &mut self.vibrating_until[haptics.hand as usize];
        if haptics.duration_ns == 0 {
            // The server may stop a vibration just after it ended here.
            if until.take().is_some() {
                tracing::info!("{side} controller vibration stopped");
            }
            return;
        }
        let running = until.is_some_and(|until| until > now);
        let length =
            u64::try_from(haptics.duration_ns).map_or(SHORTEST_VIBRATION, Duration::from_nanos);
        if running {
            tracing::debug!("{side} controller vibration continues: {haptics:?}");
        } else {
            let frequency = if haptics.frequency_hz > 0.0 {
                format!("{} Hz", haptics.frequency_hz)
            } else {
                "the headset's frequency".to_owned()
            };
            let duration = if haptics.duration_ns < 0 {
                "the shortest duration".to_owned()
            } else {
                format!("{:.1} ms", length.as_secs_f64() * 1e3)
            };
            tracing::info!(
                "{side} controller vibrates at amplitude {:.2}, {frequency}, for {duration}",
                haptics.amplitude
            );
        }
        *until = Some(now + length);
    }
}

fn tracked() -> PoseFlags {
    PoseFlags::ORIENTATION_VALID
        | PoseFlags::ORIENTATION_TRACKED
        | PoseFlags::POSITION_VALID
        | PoseFlags::POSITION_TRACKED
}

/// Grip and aim of `hand`'s controller, at fixed offsets from the head and
/// facing where the head faces.
fn controller_poses(head: &Pose, hand: Hand) -> (Pose, Pose) {
    let orientation = Quat::from_array(head.orientation);
    let offset = match hand {
        Hand::Left => LEFT_GRIP_OFFSET,
        Hand::Right => LEFT_GRIP_OFFSET * Vec3::new(-1.0, 1.0, 1.0),
    };
    let grip = Vec3::from_array(head.position) + orientation * offset;
    let aim = grip + orientation * AIM_OFFSET;
    let pose = |position: Vec3| Pose {
        orientation: head.orientation,
        position: position.to_array(),
    };
    (pose(grip), pose(aim))
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_PI_2;

    use kestrel_proto::input::Buttons;

    use super::*;
    use crate::controls::Control;

    fn poses(motion: bool, look: Look, keys: Held) -> DesktopPoses {
        DesktopPoses::new(
            motion,
            Arc::new(Mutex::new(look)),
            Arc::new(Mutex::new(keys)),
            false,
        )
    }

    fn sample(poses: &mut DesktopPoses, time: i64) -> Vec<InputRecord> {
        let mut records = Vec::new();
        poses.sample(time, &mut records);
        records
    }

    fn head(poses: &mut DesktopPoses, time: i64) -> HeadPose {
        match sample(poses, time).first() {
            Some(InputRecord::HeadPose(head)) => *head,
            other => panic!("expected a head pose first, got {other:?}"),
        }
    }

    fn assert_close(got: [f32; 3], want: [f32; 3]) {
        let distance = Vec3::from_array(got).distance(Vec3::from_array(want));
        assert!(distance < 1e-5, "{got:?} != {want:?}");
    }

    #[test]
    fn stationary_head_looks_ahead() {
        let mut poses = poses(false, Look::default(), Held::new());
        let pose = head(&mut poses, 5).pose;
        assert_eq!(pose.orientation, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(pose.position, [0.0, EYE_HEIGHT, 0.0]);
    }

    #[test]
    fn motion_turns_the_head_and_reports_its_rate() {
        let mut poses = poses(true, Look::default(), Held::new());
        head(&mut poses, 0);
        let quarter = 2_000_000_000;
        let turned = head(&mut poses, quarter);
        let expected = Quat::from_rotation_y(MOTION_AMPLITUDE).to_array();
        for (got, want) in turned.pose.orientation.iter().zip(expected) {
            assert!((got - want).abs() < 1e-5, "{got} != {want}");
        }
        assert!(turned.velocity.angular[1].abs() < 1e-5);
        assert!(turned.flags.contains(PoseFlags::ANGULAR_VELOCITY_VALID));
    }

    #[test]
    fn mouse_look_adds_pitch() {
        let look = Look {
            yaw: 0.0,
            pitch: 0.3,
        };
        let mut poses = poses(false, look, Held::new());
        let [x, _, _, w] = head(&mut poses, 0).pose.orientation;
        assert!((x - 0.15_f32.sin()).abs() < 1e-6);
        assert!((w - 0.15_f32.cos()).abs() < 1e-6);
    }

    #[test]
    fn controllers_follow_the_head() {
        let look = Look {
            yaw: FRAC_PI_2,
            pitch: 0.0,
        };
        let mut poses = poses(false, look, Held::new());
        let records = sample(&mut poses, 0);
        let grips: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                InputRecord::ControllerPose(pose) => Some(*pose),
                _ => None,
            })
            .collect();
        let [left, right] = grips.as_slice() else {
            panic!("expected two controller poses, got {grips:?}");
        };
        assert_eq!((left.hand, right.hand), (Hand::Left, Hand::Right));
        // Turned a quarter left, forward is -X and the left hand is at +Z.
        assert_close(left.grip.position, [-0.35, EYE_HEIGHT - 0.45, 0.2]);
        assert_close(right.grip.position, [-0.35, EYE_HEIGHT - 0.45, -0.2]);
        assert_close(left.aim.position, [-0.4, EYE_HEIGHT - 0.45, 0.2]);
        assert_eq!(left.grip.orientation, left.aim.orientation);
        assert!(left.flags.contains(PoseFlags::POSITION_TRACKED));
    }

    #[test]
    fn held_keys_reach_the_controller_input() {
        let keys = Held::from([(Hand::Right, Control::Squeeze)]);
        let mut poses = poses(false, Look::default(), keys);
        let inputs: Vec<_> = sample(&mut poses, 0)
            .into_iter()
            .filter_map(|record| match record {
                InputRecord::ControllerInput(input) => Some((input.hand, input.squeeze)),
                _ => None,
            })
            .collect();
        assert_eq!(inputs, [(Hand::Left, 0.0), (Hand::Right, 1.0)]);
    }

    #[test]
    fn script_presses_on_top_of_the_keys() {
        let keys = Arc::new(Mutex::new(Held::from([(Hand::Right, Control::Primary)])));
        let mut poses = DesktopPoses::new(false, Arc::default(), keys, true);
        let buttons: Vec<_> = sample(&mut poses, 0)
            .into_iter()
            .filter_map(|record| match record {
                InputRecord::ControllerInput(input) => Some((input.buttons, input.squeeze)),
                _ => None,
            })
            .collect();
        assert_eq!(
            buttons,
            [
                (Buttons::empty(), 1.0),
                (Buttons::PRIMARY_CLICK | Buttons::PRIMARY_TOUCH, 0.0)
            ]
        );
    }

    #[test]
    fn a_stop_ends_the_vibration_even_after_it_ran_out() {
        let mut poses = poses(false, Look::default(), Held::new());
        let vibration = |duration_ns| Haptics {
            hand: Hand::Left,
            duration_ns,
            frequency_hz: 0.0,
            amplitude: 0.5,
        };
        poses.haptics(&vibration(1));
        assert!(poses.vibrating_until[0].is_some());
        std::thread::sleep(Duration::from_millis(1));
        poses.haptics(&vibration(0));
        assert_eq!(poses.vibrating_until, [None, None]);
    }
}
