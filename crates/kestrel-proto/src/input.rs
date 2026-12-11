//! Tracking and controller input, and the haptics back-channel, on
//! [`StreamId::INPUT`](crate::datagram::StreamId::INPUT).
//!
//! A datagram body is a sequence of records. Records with unknown tags are
//! skipped, and bytes past the known layout of a record are ignored, so a
//! minor version can add record types or append fields.

use bitflags::bitflags;

use crate::codec::{decode_known, f32s_le, put_record_header, write_f32s};
use crate::error::{DecodeError, EncodeError};
use crate::types::{Hand, Pose, PoseFlags, Velocity};

/// Head pose sampled on the headset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeadPose {
    /// Sample time as headset `XrTime`.
    pub time: i64,
    pub flags: PoseFlags,
    pub pose: Pose,
    pub velocity: Velocity,
}

/// Controller poses sampled together.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerPose {
    /// Sample time as headset `XrTime`.
    pub time: i64,
    pub hand: Hand,
    pub flags: PoseFlags,
    pub grip: Pose,
    pub aim: Pose,
    /// Velocity of the grip pose.
    pub velocity: Velocity,
}

bitflags! {
    /// Digital controller state, named after the Oculus Touch profile.
    /// Primary is A or X, secondary is B or Y.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Buttons: u32 {
        const PRIMARY_CLICK = 1 << 0;
        const PRIMARY_TOUCH = 1 << 1;
        const SECONDARY_CLICK = 1 << 2;
        const SECONDARY_TOUCH = 1 << 3;
        const MENU_CLICK = 1 << 4;
        const THUMBSTICK_CLICK = 1 << 5;
        const THUMBSTICK_TOUCH = 1 << 6;
        const TRIGGER_TOUCH = 1 << 7;
        const THUMBREST_TOUCH = 1 << 8;
    }
}

/// Buttons and axes of one controller.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerInput {
    /// Sample time as headset `XrTime`.
    pub time: i64,
    pub hand: Hand,
    pub buttons: Buttons,
    /// 0.0 to 1.0.
    pub trigger: f32,
    /// 0.0 to 1.0.
    pub squeeze: f32,
    /// x and y, each -1.0 to 1.0.
    pub thumbstick: [f32; 2],
}

/// Where the eyes look, sampled on the headset: one gaze direction for both
/// eyes, in the view space of the head, from protocol minor version 7.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EyeGaze {
    /// Sample time as headset `XrTime`.
    pub time: i64,
    /// The orientation bits tell whether the direction holds a tracked
    /// gaze.
    pub flags: PoseFlags,
    /// A unit vector, -Z straight ahead, +X right and +Y up.
    pub direction: [f32; 3],
}

impl EyeGaze {
    /// Whether the direction is a tracked gaze that is finite and not zero.
    #[must_use]
    pub fn is_tracked(&self) -> bool {
        self.flags
            .contains(PoseFlags::ORIENTATION_VALID | PoseFlags::ORIENTATION_TRACKED)
            && self.direction.iter().all(|value| value.is_finite())
            && self.direction.iter().any(|value| *value != 0.0)
    }
}

/// Joints per hand, `XR_HAND_JOINT_COUNT_EXT`.
pub const HAND_JOINT_COUNT: usize = 26;

/// Tenths of a millimeter per meter, the unit of joint positions and radii.
const TENTHS_MM_PER_METER: f32 = 10_000.0;

/// What a quaternion component of 1 becomes.
const QUATERNION_SCALE: f32 = 32_767.0;

bitflags! {
    /// State of a [`HandJoints`] record.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct HandJointFlags: u8 {
        /// The joints hold the hand's current pose.
        const ACTIVE = 1 << 0;
    }
}

/// One joint of a [`HandJoints`] record, in the units it is sent in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HandJoint {
    /// x, y and z in tenths of a millimeter.
    pub position: [i16; 3],
    /// Quaternion x, y, z and w, each scaled by 32 767.
    pub orientation: [i16; 4],
    /// Tenths of a millimeter.
    pub radius: u8,
}

impl HandJoint {
    /// A joint at `pose`, in meters, with `radius_m` in meters. Values the
    /// record cannot hold saturate, and NaN becomes 0.
    #[must_use]
    pub fn new(pose: &Pose, radius_m: f32) -> Self {
        // Float to integer casts saturate and turn NaN into 0.
        #[expect(clippy::cast_possible_truncation, reason = "the cast saturates")]
        let to_i16 = |value: f32| value.round() as i16;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the cast saturates"
        )]
        let to_u8 = |value: f32| value.round() as u8;
        Self {
            position: pose
                .position
                .map(|meters| to_i16(meters * TENTHS_MM_PER_METER)),
            orientation: pose
                .orientation
                .map(|component| to_i16(component * QUATERNION_SCALE)),
            radius: to_u8(radius_m * TENTHS_MM_PER_METER),
        }
    }

    /// The joint's pose with the position in meters and a unit quaternion.
    /// An all-zero quaternion is the identity.
    #[must_use]
    pub fn pose(&self) -> Pose {
        let orientation = self.orientation.map(f32::from);
        let norm = orientation.iter().map(|c| c * c).sum::<f32>().sqrt();
        Pose {
            orientation: if norm == 0.0 {
                [0.0, 0.0, 0.0, 1.0]
            } else {
                orientation.map(|c| c / norm)
            },
            position: self
                .position
                .map(|tenths| f32::from(tenths) / TENTHS_MM_PER_METER),
        }
    }

    /// The joint's radius in meters.
    #[must_use]
    pub fn radius_m(&self) -> f32 {
        f32::from(self.radius) / TENTHS_MM_PER_METER
    }

    const LEN: usize = 15;

    fn from_bytes(b: &[u8; Self::LEN]) -> Self {
        let i16_at = |at: usize| i16::from_le_bytes([b[at], b[at + 1]]);
        Self {
            position: [i16_at(0), i16_at(2), i16_at(4)],
            orientation: [i16_at(6), i16_at(8), i16_at(10), i16_at(12)],
            radius: b[14],
        }
    }

    fn write_bytes(&self, out: &mut [u8]) {
        let (values, _) = out[..14].as_chunks_mut::<2>();
        for (dst, value) in values
            .iter_mut()
            .zip(self.position.iter().chain(&self.orientation))
        {
            *dst = value.to_le_bytes();
        }
        out[14] = self.radius;
    }
}

/// Value length of a [`HandJoints`] record: time, hand, flags and 26 joints.
const HAND_JOINTS_LEN: usize = 10 + HAND_JOINT_COUNT * HandJoint::LEN;

/// The joints of the hand holding one controller, sampled on the headset,
/// from protocol minor version 10.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HandJoints {
    /// Sample time as headset `XrTime`, the time of the controller pose
    /// sampled with it.
    pub time: i64,
    pub hand: Hand,
    pub flags: HandJointFlags,
    /// In `XrHandJointEXT` order, located in the controller's grip space.
    /// All zero while [`HandJointFlags::ACTIVE`] is clear.
    pub joints: [HandJoint; HAND_JOINT_COUNT],
}

/// Server to client: start a vibration, after `XrHapticVibration`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Haptics {
    pub hand: Hand,
    /// Nanoseconds. 0 stops any running vibration on this hand.
    pub duration_ns: i64,
    /// Hz. 0.0 lets the headset runtime choose.
    pub frequency_hz: f32,
    /// 0.0 to 1.0.
    pub amplitude: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "a datagram holds at most eight records, and boxing would lose Copy"
)]
pub enum InputRecord {
    HeadPose(HeadPose),
    ControllerPose(ControllerPose),
    ControllerInput(ControllerInput),
    Haptics(Haptics),
    EyeGaze(EyeGaze),
    HandJoints(HandJoints),
}

impl InputRecord {
    const HEAD_POSE: u16 = 1;
    const CONTROLLER_POSE: u16 = 2;
    const CONTROLLER_INPUT: u16 = 3;
    const HAPTICS: u16 = 4;
    const EYE_GAZE: u16 = 5;
    const HAND_JOINTS: u16 = 6;

    /// Appends the record.
    ///
    /// # Errors
    ///
    /// Fails if the record value exceeds 65 535 bytes.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        match self {
            Self::HeadPose(head) => {
                let mut buf = [0u8; 4 + 61];
                put_record_header(&mut buf, 0, Self::HEAD_POSE, 61);
                buf[4..12].copy_from_slice(&head.time.to_le_bytes());
                buf[12] = head.flags.bits();
                head.pose.write_bytes(&mut buf[13..41]);
                head.velocity.write_bytes(&mut buf[41..65]);
                out.extend_from_slice(&buf);
            }
            Self::ControllerPose(controller) => {
                let mut buf = [0u8; 4 + 90];
                put_record_header(&mut buf, 0, Self::CONTROLLER_POSE, 90);
                buf[4..12].copy_from_slice(&controller.time.to_le_bytes());
                buf[12] = controller.hand as u8;
                buf[13] = controller.flags.bits();
                controller.grip.write_bytes(&mut buf[14..42]);
                controller.aim.write_bytes(&mut buf[42..70]);
                controller.velocity.write_bytes(&mut buf[70..94]);
                out.extend_from_slice(&buf);
            }
            Self::ControllerInput(input) => {
                let mut buf = [0u8; 4 + 29];
                put_record_header(&mut buf, 0, Self::CONTROLLER_INPUT, 29);
                buf[4..12].copy_from_slice(&input.time.to_le_bytes());
                buf[12] = input.hand as u8;
                buf[13..17].copy_from_slice(&input.buttons.bits().to_le_bytes());
                write_f32s(
                    &mut buf[17..33],
                    [
                        input.trigger,
                        input.squeeze,
                        input.thumbstick[0],
                        input.thumbstick[1],
                    ],
                );
                out.extend_from_slice(&buf);
            }
            Self::Haptics(haptics) => {
                let mut buf = [0u8; 4 + 17];
                put_record_header(&mut buf, 0, Self::HAPTICS, 17);
                buf[4] = haptics.hand as u8;
                buf[5..13].copy_from_slice(&haptics.duration_ns.to_le_bytes());
                write_f32s(&mut buf[13..21], [haptics.frequency_hz, haptics.amplitude]);
                out.extend_from_slice(&buf);
            }
            Self::EyeGaze(gaze) => {
                let mut buf = [0u8; 4 + 21];
                put_record_header(&mut buf, 0, Self::EYE_GAZE, 21);
                buf[4..12].copy_from_slice(&gaze.time.to_le_bytes());
                buf[12] = gaze.flags.bits();
                write_f32s(&mut buf[13..25], gaze.direction);
                out.extend_from_slice(&buf);
            }
            Self::HandJoints(hand) => {
                let mut buf = [0u8; 4 + HAND_JOINTS_LEN];
                #[expect(clippy::cast_possible_truncation, reason = "400 fits in u16")]
                put_record_header(&mut buf, 0, Self::HAND_JOINTS, HAND_JOINTS_LEN as u16);
                buf[4..12].copy_from_slice(&hand.time.to_le_bytes());
                buf[12] = hand.hand as u8;
                buf[13] = hand.flags.bits();
                let (joints, _) = buf[14..].as_chunks_mut::<{ HandJoint::LEN }>();
                for (dst, joint) in joints.iter_mut().zip(&hand.joints) {
                    joint.write_bytes(dst);
                }
                out.extend_from_slice(&buf);
            }
        }
        Ok(())
    }

    fn decode(tag: u16, value: &[u8]) -> Option<Result<Self, DecodeError>> {
        Self::read(tag, value).transpose()
    }

    fn read(tag: u16, value: &[u8]) -> Result<Option<Self>, DecodeError> {
        Ok(Some(match tag {
            Self::HEAD_POSE => {
                let b = value.first_chunk::<61>().ok_or(DecodeError::Truncated)?;
                Self::HeadPose(HeadPose {
                    time: i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                    flags: PoseFlags::from_bits_retain(b[8]),
                    pose: Pose::from_slice(&b[9..37]),
                    velocity: Velocity::from_slice(&b[37..61]),
                })
            }
            Self::CONTROLLER_POSE => {
                let b = value.first_chunk::<90>().ok_or(DecodeError::Truncated)?;
                Self::ControllerPose(ControllerPose {
                    time: i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                    hand: Hand::from_byte(b[8])?,
                    flags: PoseFlags::from_bits_retain(b[9]),
                    grip: Pose::from_slice(&b[10..38]),
                    aim: Pose::from_slice(&b[38..66]),
                    velocity: Velocity::from_slice(&b[66..90]),
                })
            }
            Self::CONTROLLER_INPUT => {
                let b = value.first_chunk::<29>().ok_or(DecodeError::Truncated)?;
                let [trigger, squeeze, stick_x, stick_y] = f32s_le(&b[13..29]);
                Self::ControllerInput(ControllerInput {
                    time: i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                    hand: Hand::from_byte(b[8])?,
                    buttons: Buttons::from_bits_retain(u32::from_le_bytes([
                        b[9], b[10], b[11], b[12],
                    ])),
                    trigger,
                    squeeze,
                    thumbstick: [stick_x, stick_y],
                })
            }
            Self::HAPTICS => {
                let b = value.first_chunk::<17>().ok_or(DecodeError::Truncated)?;
                let [frequency_hz, amplitude] = f32s_le(&b[9..17]);
                Self::Haptics(Haptics {
                    hand: Hand::from_byte(b[0])?,
                    duration_ns: i64::from_le_bytes([
                        b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8],
                    ]),
                    frequency_hz,
                    amplitude,
                })
            }
            Self::EYE_GAZE => {
                let b = value.first_chunk::<21>().ok_or(DecodeError::Truncated)?;
                Self::EyeGaze(EyeGaze {
                    time: i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                    flags: PoseFlags::from_bits_retain(b[8]),
                    direction: f32s_le(&b[9..21]),
                })
            }
            Self::HAND_JOINTS => {
                let b = value
                    .first_chunk::<HAND_JOINTS_LEN>()
                    .ok_or(DecodeError::Truncated)?;
                let (joints, _) = b[10..].as_chunks::<{ HandJoint::LEN }>();
                Self::HandJoints(HandJoints {
                    time: i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                    hand: Hand::from_byte(b[8])?,
                    flags: HandJointFlags::from_bits_retain(b[9]),
                    joints: std::array::from_fn(|i| HandJoint::from_bytes(&joints[i])),
                })
            }
            _ => return Ok(None),
        }))
    }
}

/// Decodes the records of an input datagram body, skipping unknown tags.
/// Iteration stops after the first error.
pub fn decode(body: &[u8]) -> impl Iterator<Item = Result<InputRecord, DecodeError>> + '_ {
    decode_known(body, InputRecord::decode)
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_1_SQRT_2;

    use proptest::prelude::*;

    use super::*;
    use crate::codec::put_record;
    use crate::types::strategy;

    fn record() -> impl Strategy<Value = InputRecord> {
        let time = any::<i64>;
        prop_oneof![
            (
                time(),
                strategy::pose_flags(),
                strategy::pose(),
                strategy::velocity()
            )
                .prop_map(|(time, flags, pose, velocity)| {
                    InputRecord::HeadPose(HeadPose {
                        time,
                        flags,
                        pose,
                        velocity,
                    })
                }),
            (
                time(),
                strategy::hand(),
                strategy::pose_flags(),
                strategy::pose(),
                strategy::pose(),
                strategy::velocity(),
            )
                .prop_map(|(time, hand, flags, grip, aim, velocity)| {
                    InputRecord::ControllerPose(ControllerPose {
                        time,
                        hand,
                        flags,
                        grip,
                        aim,
                        velocity,
                    })
                }),
            (
                time(),
                strategy::hand(),
                any::<u32>(),
                strategy::finite(),
                strategy::finite(),
                proptest::array::uniform2(strategy::finite()),
            )
                .prop_map(|(time, hand, buttons, trigger, squeeze, thumbstick)| {
                    InputRecord::ControllerInput(ControllerInput {
                        time,
                        hand,
                        buttons: Buttons::from_bits_retain(buttons),
                        trigger,
                        squeeze,
                        thumbstick,
                    })
                }),
            (
                strategy::hand(),
                any::<i64>(),
                strategy::finite(),
                strategy::finite()
            )
                .prop_map(|(hand, duration_ns, frequency_hz, amplitude)| {
                    InputRecord::Haptics(Haptics {
                        hand,
                        duration_ns,
                        frequency_hz,
                        amplitude,
                    })
                }),
            (
                time(),
                strategy::pose_flags(),
                proptest::array::uniform3(strategy::finite()),
            )
                .prop_map(|(time, flags, direction)| {
                    InputRecord::EyeGaze(EyeGaze {
                        time,
                        flags,
                        direction,
                    })
                }),
            (
                time(),
                strategy::hand(),
                any::<u8>(),
                proptest::array::uniform26(joint()),
            )
                .prop_map(|(time, hand, flags, joints)| {
                    InputRecord::HandJoints(HandJoints {
                        time,
                        hand,
                        flags: HandJointFlags::from_bits_retain(flags),
                        joints,
                    })
                }),
        ]
    }

    fn joint() -> impl Strategy<Value = HandJoint> {
        (any::<[i16; 3]>(), any::<[i16; 4]>(), any::<u8>()).prop_map(
            |(position, orientation, radius)| HandJoint {
                position,
                orientation,
                radius,
            },
        )
    }

    fn inactive_hand(hand: Hand) -> HandJoints {
        HandJoints {
            time: 0,
            hand,
            flags: HandJointFlags::empty(),
            joints: [HandJoint::default(); HAND_JOINT_COUNT],
        }
    }

    fn encode_all(records: &[InputRecord]) -> Vec<u8> {
        let mut out = Vec::new();
        for record in records {
            record.encode(&mut out).unwrap();
        }
        out
    }

    #[test]
    fn record_lengths() {
        let lengths: Vec<_> = [
            InputRecord::HeadPose(HeadPose {
                time: 0,
                flags: PoseFlags::empty(),
                pose: Pose::default(),
                velocity: Velocity::default(),
            }),
            InputRecord::ControllerPose(ControllerPose {
                time: 0,
                hand: Hand::Left,
                flags: PoseFlags::empty(),
                grip: Pose::default(),
                aim: Pose::default(),
                velocity: Velocity::default(),
            }),
            InputRecord::ControllerInput(ControllerInput {
                time: 0,
                hand: Hand::Right,
                buttons: Buttons::empty(),
                trigger: 0.0,
                squeeze: 0.0,
                thumbstick: [0.0; 2],
            }),
            InputRecord::Haptics(Haptics {
                hand: Hand::Left,
                duration_ns: 0,
                frequency_hz: 0.0,
                amplitude: 0.0,
            }),
            InputRecord::EyeGaze(EyeGaze {
                time: 0,
                flags: PoseFlags::empty(),
                direction: [0.0, 0.0, -1.0],
            }),
            InputRecord::HandJoints(inactive_hand(Hand::Left)),
        ]
        .iter()
        .map(|record| encode_all(&[*record]).len() - 4)
        .collect();
        assert_eq!(lengths, [61, 90, 29, 17, 21, 400]);
    }

    #[test]
    fn only_a_tracked_finite_gaze_counts() {
        let tracked = PoseFlags::ORIENTATION_VALID | PoseFlags::ORIENTATION_TRACKED;
        let gaze = |flags, direction| EyeGaze {
            time: 0,
            flags,
            direction,
        };
        assert!(gaze(tracked, [0.0, 0.0, -1.0]).is_tracked());
        assert!(!gaze(PoseFlags::ORIENTATION_VALID, [0.0, 0.0, -1.0]).is_tracked());
        assert!(!gaze(tracked, [0.0, f32::NAN, -1.0]).is_tracked());
        assert!(!gaze(tracked, [0.0; 3]).is_tracked());
    }

    #[test]
    fn hand_joints_are_little_endian_in_joint_order() {
        let mut joints = [HandJoint::default(); HAND_JOINT_COUNT];
        joints[0] = HandJoint {
            position: [1, -2, 300],
            orientation: [0, 0, -32_767, 1],
            radius: 85,
        };
        joints[25].radius = 7;
        let out = encode_all(&[InputRecord::HandJoints(HandJoints {
            time: 1,
            hand: Hand::Right,
            flags: HandJointFlags::ACTIVE,
            joints,
        })]);
        #[rustfmt::skip]
        let head = [
            6, 0, 0x90, 0x01,
            1, 0, 0, 0, 0, 0, 0, 0,
            1,
            1,
            0x01, 0x00, 0xfe, 0xff, 0x2c, 0x01,
            0x00, 0x00, 0x00, 0x00, 0x01, 0x80, 0x01, 0x00,
            85,
        ];
        assert_eq!(out.len(), 404);
        assert_eq!(out[..head.len()], head);
        assert_eq!(out[head.len()..403], [0; 403 - 29]);
        assert_eq!(out[403], 7);
    }

    #[test]
    fn joints_quantize_to_tenths_of_a_millimeter() {
        let pose = Pose {
            orientation: [0.0, 0.0, FRAC_1_SQRT_2, FRAC_1_SQRT_2],
            position: [0.012_34, -0.1, 0.000_04],
        };
        let joint = HandJoint::new(&pose, 0.008_5);
        assert_eq!(
            joint,
            HandJoint {
                position: [123, -1000, 0],
                orientation: [0, 0, 23_170, 23_170],
                radius: 85,
            }
        );
        let back = joint.pose();
        assert!((back.position[0] - 0.0123).abs() < 1e-7);
        assert!((back.orientation[2] - FRAC_1_SQRT_2).abs() < 1e-6);
        assert!((joint.radius_m() - 0.0085).abs() < 1e-7);
    }

    #[test]
    fn out_of_range_joints_saturate() {
        let pose = Pose {
            orientation: [2.0, -2.0, f32::NAN, f32::INFINITY],
            position: [4.0, -4.0, f32::NAN],
        };
        assert_eq!(
            HandJoint::new(&pose, 0.1),
            HandJoint {
                position: [i16::MAX, i16::MIN, 0],
                orientation: [i16::MAX, i16::MIN, 0, i16::MAX],
                radius: u8::MAX,
            }
        );
        assert_eq!(HandJoint::new(&Pose::default(), -1.0).radius, 0);
    }

    #[test]
    fn decoded_orientations_are_unit_quaternions() {
        let joint = HandJoint {
            position: [0; 3],
            orientation: [100, 0, 0, 100],
            radius: 0,
        };
        let [x, y, z, w] = joint.pose().orientation;
        assert!((x - FRAC_1_SQRT_2).abs() < 1e-6);
        assert!((w - x).abs() < 1e-6 && y == 0.0 && z == 0.0);
        assert_eq!(
            HandJoint::default().pose().orientation,
            [0.0, 0.0, 0.0, 1.0]
        );
    }

    #[test]
    fn invalid_hand_is_rejected() {
        let mut out = encode_all(&[InputRecord::Haptics(Haptics {
            hand: Hand::Left,
            duration_ns: 0,
            frequency_hz: 0.0,
            amplitude: 0.0,
        })]);
        out[4] = 2;
        assert_eq!(
            decode(&out).collect::<Vec<_>>(),
            [Err(DecodeError::InvalidValue {
                what: "hand",
                value: 2
            })]
        );
    }

    proptest! {
        #[test]
        fn round_trip(records in proptest::collection::vec(record(), 0..6)) {
            let out = encode_all(&records);
            prop_assert_eq!(decode(&out).collect::<Result<Vec<_>, _>>(), Ok(records));
        }

        #[test]
        fn unknown_tags_are_skipped(
            records in proptest::collection::vec(record(), 1..4),
            tag in 7u16..,
            value in proptest::collection::vec(any::<u8>(), 0..32),
        ) {
            let mut out = Vec::new();
            for record in &records {
                put_record(&mut out, tag, |out| out.extend_from_slice(&value)).unwrap();
                record.encode(&mut out).unwrap();
            }
            prop_assert_eq!(decode(&out).collect::<Result<Vec<_>, _>>(), Ok(records));
        }

        #[test]
        fn appended_fields_are_ignored(record in record(), extra in proptest::collection::vec(any::<u8>(), 1..16)) {
            let mut out = encode_all(&[record]);
            let len = u16::from_le_bytes([out[2], out[3]]) + u16::try_from(extra.len()).unwrap();
            out[2..4].copy_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&extra);
            prop_assert_eq!(decode(&out).collect::<Vec<_>>(), vec![Ok(record)]);
        }

        #[test]
        fn truncated_record_ends_in_error(record in record(), cut in 1usize..94) {
            let out = encode_all(&[record]);
            let results: Vec<_> = decode(&out[..cut.min(out.len() - 1)]).collect();
            prop_assert_eq!(results.len(), 1);
            prop_assert!(results[0].is_err());
        }

        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..128)) {
            for result in decode(&bytes) {
                let _ = result;
            }
        }
    }
}
